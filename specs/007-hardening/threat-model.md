# Threat model

**Parent:** [security.md](security.md) §6 item 24 (ASVS 1.1.2).
**Method:** STRIDE per trust boundary. Each threat names its control and the test that proves the control, or the item of `security.md` §6 that covers it. Severity follows `security.md` §1. Update this file whenever a plugin adds a boundary (a new inbound hook, outbound host, runner, or credential type); the checklist at the end says what to look at.

## 1. What is worth protecting

| Asset | Where it lives | Why it matters |
|---|---|---|
| Tenants' repositories and data repos | The person's Git host; runner checkouts while a task runs | A project is someone's code and content. Reading one is a breach; writing one can change a live site. |
| Credentials people hand over | `secrets-*` (envelope-sealed), VCS tokens, cloud tokens, webhook secrets, staff TOTP (all sealed) | Each one reaches outside Ever One: a Git host, a cloud, a provider. |
| Credentials Ever One issues | Sessions, API keys, sign-in links, invitations, device codes, MCP grants, runner and console tokens | Each one is a way in. They are stored as SHA-256 hashes only. |
| Billing integrity | `p_billing`, the ledger, Stripe | Time and AI cost are money: under-metering loses it, over-metering charges people wrongly. |
| Compute | Runners (local, Docker, Kubernetes, Trigger.dev), BYO servers | Running someone else's code, or running ours on someone else's bill. |
| The audit log | `one_audit` (append-only by trigger) | Who did what. It must survive an attacker who gets in. |
| Personal data | Emails, names, avatars, session addresses | Exposure or enumeration harms people directly. |

## 2. Who might attack

- **Anyone on the internet:** sign-in, webhook endpoints, public sites, MCP registration.
- **A signed-in person acting outside their role:** a viewer who wants to write, or a member who wants admin.
- **A member of another team:** the tenant boundary is the most important one.
- **A program running in a runner:** the person's own code, or code in their dependencies.
- **Text the assistant reads:** prompt injection through repositories, issues or web pages.
- **An MCP client the person approved, or one that only says it is:** OAuth 2.1.
- **A Git host, Stripe, or another provider sending webhooks:** or someone pretending to be one.
- **Staff with admin access:** step-up and audit apply.
- **A compromised dependency:** crates, npm packages, base images.

## 3. Trust boundaries and threats

### B1. Browser ↔ API

| STRIDE | Threat | Control | Proof and limits |
|---|---|---|---|
| S | A stolen or guessed session | 256-bit tokens, stored hashed; `HttpOnly`, `Secure`, `SameSite=Lax` cookies; sessions can be revoked, and revoking ends live streams at once | `security_headers_and_cookie_attributes`, `account_sessions_and_deletion`, `a_removed_member_loses_their_event_stream_at_once` |
| S | Signing in as someone through a provider whose email check is weak, or claiming their address before they sign up | Only a *claimed* verified email signs in by address or starts an account. Facebook's is only implied, so it does neither: the person signs in by email link, then connects Facebook from settings (S3). The refusal names no address and is the same whether or not one has an account. | `a_facebook_address_is_implied_not_claimed`, `an_implied_email_starts_no_account_and_joins_none` |
| T | Cross-site writes (CSRF) | Double-submit token on every cookie-authenticated non-GET request; no CORS layer; WebSocket `Origin` checked | `sign_in_teams_invitations_roles_keys_and_csrf`, `only_our_origin_may_open_a_browser_socket` |
| I | Script injection, framing, sniffing | CSP `default-src 'self'`, `frame-ancestors 'none'`, `nosniff`, HSTS, COOP | `security_headers_and_cookie_attributes`. **Limit:** `style-src 'unsafe-inline'` is wider than needed |
| D | Flooding sign-in links, device codes or event streams, or locking a network out of `0 login` | Per-address and per-email limits on links. Device codes: a caller (an IPv4 address, an IPv6 /64) may have 5 waiting and ask for 20 in any sliding hour; a network (an IPv4 /24, an IPv6 /48) may have 500 waiting, a backstop that takes 100 callers in it to fill. Past 100,000 waiting from everyone, a network that holds its fair share (the 100,000 over the networks waiting) is refused; nobody's codes are ever deleted to admit someone else. The check and the insert are one transaction, serialised per network; everyone's total is a per-process snapshot, never a count per request (S2). Streams, on each process: 32 for an account's browser sessions, or per address when signed out; 4 per API key and 16 for all of an account's keys, which never take the browser's; 256 for everyone signed out together (S1). The address: a forwarding header is believed only from a peer in `ONE_TRUSTED_PROXIES` (its `ONE_CLIENT_IP_HEADER`, every line, past the trusted hops), else the socket peer; off loopback `serve` refuses to start without that list. A header that holds no address is one shared key, never the client's text | `sign_in_links_are_rate_limited_per_address`, `device_codes_are_limited_per_caller_and_per_network`, `past_the_valve_no_network_loses_its_codes`, `streams_are_capped_per_holder_and_released_on_drop`, `keys_hold_their_own_streams_never_the_sessions`, `everyone_signed_out_shares_one_ceiling`, `only_a_trusted_peer_names_the_client`, `a_line_the_proxy_appends_wins_over_the_clients`, `off_loopback_the_operator_says_who_names_the_address`. **Limit:** a trusted proxy passes on a header it does not overwrite, so every path in must go through it (a tunnel, authenticated origin pulls, or a network policy); with `*`, or an ingress reachable around the proxy, a caller still names its own address (T7). Unrelated people who share a network (a carrier's NAT, a cloud provider's range, a mobile carrier's /48) share its 500 waiting codes: one party needs 100 addresses there to fill them |
| E | Acting outside one's role or team | Every route goes through `Access::require` with a `<plugin>:<verb>` token; base roles grant by verb; the audit log is an admin read, and the list of pending invitations needs `teams:invite`, because both name invitees (S4) | `escalation_and_key_limits_hold`, `base_roles_grant_by_verb`, `sign_in_teams_invitations_roles_keys_and_csrf` (a member is refused the invitations list, an admin gets it) |
| E | Scoped rights (spec 044): acting on a project, environment, resource or server beyond one's role bindings, granting more than one holds, or a key outliving the rights it was made under | Every hosting route and action checks its token on the object's scope (`authorize_scoped`; lists through `visible`, compiled to SQL); bindings only add (no deny rules) and never grant team-level tokens; an object outside every readable scope answers 404, inside one a missing token 403; nobody grants what they do not hold at that scope; a key never exceeds its owner and is narrowed by its `restrict`, CIDRs and rate limit on each request; changes take effect on the next request and end streams that lost read access within a second; `access.check` explains a decision with the same evaluator, naming other people only to `access:read` holders | `the_evaluator_agrees_with_the_reference_model` (10,000 random holders, `granted_by` included), `the_list_filter_in_sql_selects_what_the_evaluator_allows`, `a_guest_reaches_through_rest_only_what_a_binding_names`, `every_scoped_action_refuses_a_guest_outside_its_bindings`, `every_hosting_action_refuses_a_guest_without_bindings`, `a_keys_limits_narrow_what_its_owner_may_do`, `a_service_account_acts_only_through_its_bindings`, `access_check_explains_scenario_one`, `scoped_checks_stay_cheap_with_five_thousand_bindings`. **Limit:** a live topic or a search document whose publisher writes no scope follows the team role, not bindings |
| E | Staff reaching into a team | No impersonation: staff act only under a support grant the team's owner approved (projects, `viewer` or `operator`, at most 72 hours), which writes expiring bindings; every entry they write carries `support_grant_id`; the owner revokes at any time; without a grant staff get 404 | `support_access_is_asked_approved_audited_and_revoked` |
| S | A stolen email link or session approving a protected deploy | Approval rules may require a recent sign-in or second-factor proof (`recent_auth_minutes`); an API key is then refused; a team may require every person to hold a second factor (passkey or TOTP; service accounts exempt), and the last factor cannot be removed while it does | `an_action_waits_for_people_to_approve_it`, `second_factors_enrol_step_up_and_recover`, `passkeys_register_and_step_up`, `a_team_can_require_a_second_factor` |
| R | Denying an action | Audit rows are written in the action's own transaction; staff and MCP calls fail closed; security events go to `ever_one::security` | `the_assistant_acts_through_actions_as_the_person`; item 23 |

### B2. API ↔ Postgres

| STRIDE | Threat | Control | Proof and limits |
|---|---|---|---|
| I | A database dump, backup or read replica exposes secrets | Issued credentials are stored as hashes. Credentials people hand over are sealed with AES-256-GCM, with AAD bound to their row. Queued mail (it carries links) is sealed with the fixed AAD `mail.send`. A sent message keeps only its tag, and the core's upkeep (`housekeeping.rs`, not the mail plugin: the queue is the core's) strips delivered mail and any parked mail in plain text | `secrets_rest_only_as_hashes_or_ciphertext` (every column of every base table, any type, as text and as hex; session tokens, API keys whole and in parts, sign-in links, invitations, secret values, device codes, webhook secrets, a team's SSO client secret), `job_and_connection_tokens_rest_only_as_hashes_or_ciphertext` (the same search, each token whole and without its prefix, before any refresh or rotation replaces its row and again at the end: MCP codes, access and refresh tokens; console runner (relay), `EVER_AUTH_TOKEN` and OTLP tokens; task callback and identity tokens, also as queued sealed for a BYO server's agent; BYO-server, enrolment and enrolled-server tokens and a connected cloud's API token; a log ingest token; GitHub and GitLab access and refresh tokens from a stand-in host), `a_sent_message_leaves_only_its_tag`, `the_queue_strips_mail_it_is_done_with`. Not searched for by either proof: hosting site tokens, GitLab hook secrets, staff TOTP secrets and Doppler tokens (security.md item 17) |
| T | Rewriting history | `one_audit` refuses `UPDATE`, `DELETE` and `TRUNCATE` (trigger); with per-plugin roles no runtime login owns it | `the_runtime_cannot_rewrite_history_or_change_the_schema`; §6 item 6 |
| E | One plugin reading another's schema | Plugins own `p_<id>` schemas. With `ONE_DB_ROLES=isolated` each plugin's pool is its own login and reaches nothing else; with `off`, the default, one login serves them all (spec 010). Work on the core's tables stays in the core: stripping the job queue's mail is the core's upkeep, with its index in a core migration (spec 010 A.4) | `a_plugin_role_cannot_read_another_plugins_sealed_table`, `no_plugin_reaches_a_sealed_table_it_does_not_own`; item 21 |
| I | A leaked or old seal key | A `kid`-versioned key ring; old keys still open. `ever-one reseal --to <kid>` re-seals every declared column, and the mail waiting in the queue (parked mail too), under the current key. It exits 2 while anything a key is needed for is left, such as a job a worker held, or parked mail under a key the ring does not hold, so an old key is retired only when nothing needs it (item 20). The public test key is refused by its bytes, under any id, off loopback, by `serve`, the worker and `reseal` alike | `reseal_moves_values_to_the_current_key`, `reseal_moves_waiting_mail_to_the_current_key`, `parked_mail_no_key_opens_holds_no_key_back`, `the_public_test_seal_key_never_leaves_this_machine` |

### B3. API ↔ runners ↔ the person's program

| STRIDE | Threat | Control | Proof and limits |
|---|---|---|---|
| E | A member runs code on the API host | `runner-local` is opt-in off loopback, and `PUT /v1/compute` refuses `local` where it is not offered (T1) | §6 item 1. **Limit:** there is no operator allow-list for the other runners |
| I | The program reads the runner's token or the clone credentials | Agent variables are stripped from the program's environment; the token goes to git only as `http.extraHeader`; the process is non-dumpable on Linux | `the_program_never_sees_agent_variables` |
| T | A task pushes more than it should | Only the declared push paths are committed; a lockfile group commits only the tracked member; a failed push fails the task | `a_project_that_tracks_one_lockfile_never_gains_another` |
| E | Install scripts in a dependency run during a census | Dependencies are installed with `--ignore-scripts`; the framework reads manifests only | `the_lockfile_picks_the_install` |
| S | A forged result or log from outside the runner | Callbacks carry a per-task bearer token, stored hashed and compared in constant time | `a_forged_task_callback_is_refused` |

### B4. API ↔ Git hosts and other outbound services

| STRIDE | Threat | Control | Proof and limits |
|---|---|---|---|
| I | SSRF into the cluster or cloud metadata | `ever_one_outbound`: only a plugin's declared hosts and configured endpoints resolve; every redirect hop is checked; webhook delivery pins the checked address | §6 items 5 and 21 (outbound part) |
| E | Reading a repo nobody in the team can see (registry read-back, watches) | A member must see the repo before it is mirrored; watches re-check access every six hours (T2, T9) | §6 items 2 and 9 |
| I | Tokens in URLs (hosting revalidate, the console OTLP path) | Hosting tokens are sealed. Paths with tokens are never logged (refusals are logged by area). | **Limit:** tokens in hosting URLs follow the framework's contract (T8) |

### B5. Inbound webhooks and callbacks

| STRIDE | Threat | Control | Proof and limits |
|---|---|---|---|
| S | A forged GitHub, GitLab or Stripe event | HMAC verified on the raw body (GitHub, Stripe with a 300 s tolerance); a hashed per-watch secret (GitLab); events de-duplicated; billing re-reads the subscription rather than trusting the payload | `github_webhook_paths_verify_and_dedupe`, `a_signed_stripe_webhook_is_verified` |
| T | Self-reported AI cost from a project | The OTLP ingest checks a per-session token first, caps each span and each export, and counts each call once | `costs` unit tests. **Accepted:** cost is self-reported (spec 007 decision 9). |

### B6. MCP clients and the assistant

| STRIDE | Threat | Control | Proof and limits |
|---|---|---|---|
| S | A client poses as a trusted app | The consent page names the destination host and marks the app as unverified; codes use PKCE; tokens are bound to this installation's `/mcp` | `mcp_clients_sign_in_with_oauth` |
| T | A replayed code or refresh token | A used code, or any spent refresh token, revokes the whole grant | `mcp_clients_sign_in_with_oauth` |
| D | A client or key the person approved holds their live streams | A key has 4 streams of its own, and all of an account's keys 16, counted apart from the browser's 32, so revoking is not the only way back (S1) | `keys_hold_their_own_streams_never_the_sessions`, `keys_at_their_stream_caps_leave_the_owners_pages_online` |
| E | Prompt injection makes the assistant act | The assistant acts only through actions, as the person, with their permissions; inputs are validated against each action's schema; every call is audited before it runs | `the_assistant_acts_through_actions_as_the_person`, §6 item 16 |

### B7. Operators and supply chain

| STRIDE | Threat | Control | Proof and limits |
|---|---|---|---|
| I | Development defaults in production | Development mode needs `ONE_DEV=1` on a network bind; mail capture and previews are loopback-only; `ONE_SEAL_KEYS` is required off loopback; the public test key is refused off loopback and on a network bind, `ONE_DEV=1` or not; `ONE_TRUSTED_PROXIES` is required off loopback. Loopback is the public URL's host as a browser parses it, so a user name in the URL is not the host | `development_mode_is_never_an_accident_on_a_network_bind`, `mail_capture_answers_only_this_machine`, `the_public_test_seal_key_never_leaves_this_machine`, `only_this_machine_is_loopback`, `off_loopback_the_operator_says_who_names_the_address` |
| T | A compromised dependency or action | `cargo deny` advisories in CI; every action pinned to a commit SHA; a frozen install and a pinned `EVER_CLI_VERSION` in the image | §6 item 14 |
| E | Staff abuse | Staff need TOTP step-up, with an atomic lockout; every staff change is audited in its own transaction | §6 items 6 and 10 |

### B8. API ↔ a team's identity provider

A team's own OpenID Connect issuer (`sso-oidc`, R24, [spec 011](../011-workspace-sso/spec.md)) is run by that team's admins: it can assert any `sub`, any address and `email_verified: true`. The threats are spec 011's T-a to T-h.

| STRIDE | Threat | Control | Proof and limits |
|---|---|---|---|
| S | T-a: the issuer asserts someone's address and takes over their account | An SSO identity is `(config_id, sub)`. An assertion never joins an existing account: existing members link from their own account-wide session (R2, R3), and an address an account already owns is refused (R4). Team issuers never enter the installation-wide sign-in providers | `an_idp_cannot_claim_an_existing_account_by_email`, `linking_needs_the_accounts_own_session` |
| E | T-b: a correctly linked person's SSO session reaches beyond the team | Sessions it creates are `Principal::WorkspaceSession`, bound to the team: other workspaces answer 404; account settings, Git connections, creating teams, accepting invitations, switching and the staff tools refuse it; `me` lists the one team. The person's own Git token never follows it, or a key it approves, or the assistant asked in it (`Principal::team_sso`): such a key cannot hold `github:token` and `ever-auth` refuses it; consoles and tasks they start are `scoped` (public repositories clone without credentials, private ones are refused, `JobIdentity::git = false`); they only watch a console started from a full sign-in; and `projects` lists, creates and imports the person's own repositories only from their full browser session | `an_sso_session_reaches_its_team_only`, `the_same_subject_in_two_teams_is_two_people`, `an_sso_session_never_reaches_the_persons_git_token`, `work_started_from_an_sso_session_gets_no_git_token` |
| S | T-c: JIT pre-creates an account for an address the issuer does not own | JIT and invitations admit only addresses in the team's DNS-verified domains (`_ever-sso.<name>` TXT, one team per name, public suffixes and the platform's zones refused); a record that disappears makes the name `failed` and stops JIT | `an_idp_cannot_create_accounts_outside_verified_domains`, `domains_verify_by_txt_and_belong_to_one_team`, `invitations_admit_sso_sign_ins_without_jit` |
| S | T-d: the same `sub` from two issuers, or a re-pointed issuer reusing old subjects | Bindings are per config; a config's issuer and client never change in place (a new one is a new config, with no bindings) | `the_same_subject_in_two_teams_is_two_people`, `sso_issuer_and_client_cannot_change_in_place` |
| I | T-e: SSRF through the issuer URL or the endpoints its discovery names | Every call goes through `ever_one_outbound::public`: https only off loopback, private and reserved addresses refused after resolution and pinned, no redirects, answers capped at 64 KiB, a time limit; discovery must name the configured issuer; per-team discovery is rate-limited | `discovery_refuses_impostor_issuers_redirects_and_oversized_answers`, `discovery_refuses_private_addresses_off_loopback`, `crates/outbound` unit tests |
| T | T-f: mix-up, login CSRF and replay at the callback | `/start` refuses cross-site navigations (`Sec-Fetch-Site`), so another site cannot plant a flow; one callback per config; the flow (state hashed, nonce, PKCE verifier, ten minutes) is single-use and bound to the starting browser by a cookie; RFC 9207 `iss` is checked when advertised; the ID token's `iss`, `aud`, `azp`, `exp`, `iat` and nonce are validated | `the_callback_is_single_use_browser_bound_and_per_config`, `id_token_claims_are_checked`, `a_round_trip_starts_only_from_ever_one` |
| E | T-g: sessions, proofs and keys outlive a change | Deleting the config, unlinking an identity or removing a member revokes the sessions, proofs and keys issued under the method in the same transaction, and open streams end at once; a removed member is not provisioned again until re-invited (R8); SSO sessions last `session_hours` and CLI keys under SSO 30 days | `removing_the_provider_revokes_its_sessions_proofs_and_keys`, `a_removed_member_is_not_provisioned_again`, `enforcement_refuses_other_sessions_and_older_keys` |
| D | T-h: a broken issuer locks everyone out | Enforcement turns on only from a session that just signed in with the method; the owner can always turn it off from any browser session (audited `owner-without-sso`, every admin mailed) | `enforcement_needs_a_working_sso_session_first`, `the_owner_can_always_turn_enforcement_off` |
| I | The client secret leaks | Write-only, sealed with AAD naming its row, resealed with the ring, never in answers, events or audit rows | `sso_config_secrets_are_write_only_and_sealed`, `secrets_rest_only_as_hashes_or_ciphertext`, `reseal_moves_values_to_the_current_key` |

### B9. API ↔ a CI provider's identity tokens (keyless federation)

A CI job exchanges its provider's OpenID Connect token for a 15-minute key of a service account (`POST /v1/teams/token-exchange`, spec 044 decision 16). The provider, and anyone who can run a job there, is outside the team.

| STRIDE | Threat | Control | Proof and limits |
|---|---|---|---|
| S | Any repository's job acting as the team's service account | A trust rule must pin the repository or project it trusts with a literal owner (`acme/*`, never `*/shop` or `*`); its claims match exactly or by glob; at most 20 rules per account; the audience defaults to the API's own address | `a_ci_token_is_exchanged_for_a_short_key_when_a_rule_trusts_it` |
| S | A forged or replayed token | The signature is checked against the issuer's keys (its discovery document must name the same issuer), with `exp`, `nbf`, `iat` and `aud` checked within 60 seconds of skew; the key minted lasts 15 minutes | `a_ci_token_is_exchanged_for_a_short_key_when_a_rule_trusts_it` |
| I | SSRF through an issuer URL | Issuers must be public `https` URLs when a rule is written; discovery and keys are fetched through `ever_one_outbound::public` (private addresses refused after resolution, no redirects, capped answers, a time limit), cached an hour and fetched again, at most every five minutes, on an unknown key id | `crates/outbound` unit tests; the exchange's e2e against a fake issuer |
| I | Learning which service accounts exist | Every refusal past the request's shape is `400 invalid_grant` about the caller's own token; a missing account and a rule that does not match read the same | `a_ci_token_is_exchanged_for_a_short_key_when_a_rule_trusts_it` |
| R | Denying what a CI job did | Each exchange is audited with the claims it matched; the key is a row the audit names after it expires; the job's actions are the service account's (`service:<name>`) | as above |

## 4. Accepted risks

- **Email-link sign-in is the baseline factor for ordinary accounts.** Passkeys and TOTP exist (spec 044 decision 26a) and a team may require them (item 22).
- **Sessions have no idle timeout, and personal keys no default expiry** (T11, item 11).
- **AI cost in a console session is self-reported** (spec 007 decision 9).
- **Runner programs run as the agent's user.** Isolation is the runner's job: a container or pod per task, never the API host off loopback.

## 5. When a plugin adds a boundary

Before such a plugin is merged:

1. **Inbound HTTP that skips the session** (a webhook or callback): verify a signature or token on the raw body, de-duplicate, and add an e2e test with a forged request.
2. **Outbound calls:** declare the hosts in the manifest and build the client with `ever_one_outbound::builder`.
3. **A new credential:** store issued ones as hashes and received ones sealed, with AAD bound to the row; extend `secrets_rest_only_as_hashes_or_ciphertext` with it (or `job_and_connection_tokens_rest_only_as_hashes_or_ciphertext`, for a token that work runs with or that a connection hands over).
4. **A permission:** name it `<plugin>:<verb>`. A read that shows other people's details goes in `ADMIN_READS`. A hosting plugin uses the hosting verbs (or declares an extra verb with its level), checks each object's scope, lists through `visible`, and lists sensitive reads in `sensitive_reads`.
5. **Runner work:** declare push paths narrowly; never put credentials in the program's environment.
6. **New events:** list their crossing fields in `event_fields`, never a token or an email.
7. **Update this file** and `security.md` §6.
