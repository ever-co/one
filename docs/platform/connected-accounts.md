# Connected accounts

How Ever One reads an account you already have at a cloud provider or at another platform, lists
what it holds next to what discovery found on your servers, and later brings it under One. This
page describes what the build contains today: the `accounts` plugin (connect, verify, scan,
disconnect, adopt a server, import a project) with its API, its [console](#the-console) and
[CLI](#the-cli), the interfaces for account providers and importers, [DigitalOcean](#digitalocean),
the optional [Boat](#boat), [Contabo](#contabo), [Linode](#linode) and
[OVHcloud Public Cloud](#ovhcloud-public-cloud) connectors, a one-time
[Hetzner Cloud](#hetzner-cloud) preview
and the fake provider the tests and demos use.
Spec 081 covers additional providers and importers.

For an existing machine without an account connector, follow [manual fleet enrolment](#manual-fleet-enrolment).

## Manual fleet enrolment

You can add a Linux VM that you administer without disclosing its cloud API token. This also
works after a one-time inventory preview. The installation's provisioning integration is
separate.

1. In the workspace that will manage the VM, create a short-lived, single-use
   [enrolment token](/platform/compute#enrolment-tokens). Choose the agent policy and server group
   for that workload. A permitted automation can use `compute.node_tokens.create` with
   `{"name":"build-host","uses":1,"expires_in_hours":1}`.
2. Run the returned install command on the intended machine. Treat it as a secret. Do not copy
   the command, token or any cloud credentials into an agent conversation or build log.
3. Check that the [server and node agent](/platform/compute#servers-and-the-node-agent) are
   connected. Verify the group, placement policy and reported capabilities before assigning work.

The provider continues to bill the VM. [Removing the agent](/platform/compute#uninstall-the-agent)
leaves the VM in the provider account. A temporary sandbox or a machine you cannot administer
is unsuitable for this flow.

## Connecting an account

`POST /v1/accounts` (action `accounts.connect`, permission `accounts:connect`, admins and owners by
default). Connections and inventory previews share a limit of 10 attempts per minute per workspace.

```json
{ "provider": "fake", "name": "Production", "method": "token",
  "fields": { "account": "small", "token": "…" } }
```

1. The provider, the method and its fields are checked (every field present, 16 KiB per field,
   64 KiB in all).
2. The credential is **verified** with the provider, and one page of each kind it lists is read
   (probes, read calls only). Nothing is saved before this: a refused credential answers
   `422 credential_refused` and leaves no row anywhere; a credential that may read nothing answers
   `422 nothing_readable`; the same account connected twice in a workspace answers
   `409 already_connected`.
3. The credential is written to the workspace's **secrets backend**, field by field, at the
   connection's own address (`<workspace>/acc_…/_/<field>`). The backend is the plugin setting
   `credential_backend` (default `ever`, envelope-encrypted; `openbao` also qualifies); one that
   cannot read values back, address a slot or **erase a value with every version it kept** is
   refused when the server starts. If the backend refuses a field, the connect answers
   `503 backend_failed`: the fields already written are erased and the `pending` row deleted, or,
   when the erase fails too, the row stays `pending` (no one sees it) so `accounts.prune` finds the
   addresses and finishes an hour later.
4. The connection is `ok`, with the kinds its credential reads and lacks; the first scan follows
   (the answer's `first_scan`).

No table, event, audit entry, log line or answer holds a credential value: they hold the backend's
name and the field names. A credential's address is read by the `accounts` plugin only: the
generic resolution every variable, reference and release goes through refuses an `acc_…` slot
(the prefix is `ever_one_secrets_api::ACCOUNT_SLOT_PREFIX`), so no variable can carry an
account's credential into a run.

The assistant never sees a credential either:

- Every input that carries a credential is `writeOnly` in its action's schema:
  `accounts.connect`'s fields, `secrets.bind`'s `credential`, `sources.connect`'s `token`,
  `client_secret` and `password`, a registry login's `password` (`registry.create`,
  `registry.update`), `compute.servers.ssh.set`'s `private_key` and a cluster's `kubeconfig`
  (`kubernetes.attach`, `kubernetes.update`). A server test fails when an action's input is named
  like a credential, or described as stored sealed, never shown again or a credential, and is not
  `writeOnly`.
- The model is shown each action **without** its `writeOnly` inputs, so every path that needs no
  credential stays the assistant's: it can set a server's SSH access with a generated key, connect
  a source that takes no token, or create a registry without a login. An action whose required
  input is a credential (`accounts.connect`) is not offered at all.
- A tool call the model makes is kept with its `writeOnly` values replaced, checked against the
  action's whole input (wherever they sit: nested objects, lists, alternatives, references), and a
  call that gives one anyway is refused when it runs. A call to a tool it was not offered is kept
  with `{}`.
- A value that is a secret only in some calls is masked in what the conversation keeps, as the
  action's own schema says (`x-kept-when`): `variables.set`'s `value` is kept only for a `plain` or
  `reference` variable or a file that is not secret (a set without `kind` may change an existing
  secret, so it is masked too), and `variables.import`'s text is kept as `[redacted]` alone (a line
  inside a multi-line quoted value can read like an assignment); the import's answer names the
  entries. The call runs with what the model sent. A message that waits for the person's
  confirmation runs from what was kept, so a call of it whose value was masked there is refused
  when the person confirms (with the reason), never run with the mask as its value.
- A call that holds one of the assistant's masks anywhere in its input (`[redacted]`,
  `[redacted:key]`, `[redacted:private-key]`, `[issued, not kept here]`, exactly, brackets
  included) is refused before it runs, in a turn and at a confirmation: the model sees these where
  a value was and may copy one, which would store the label as the value. The answer sends the
  person to the console. "redacted" in prose is a value like any other.
- An action whose answer shows a value once (a source webhook's secret, a registry hook's URL, a
  deploy hook's token and signing secret, a service account's deploy token key, a server's token
  and install command) declares those fields (`Action::shown_once`), and a server test fails when
  a description says a value is shown once and the action declares none. The assistant offers
  these actions, and a call to one always waits for the person's confirmation, a create included.
  It runs once the confirmation takes it, and the confirmation's answer is where the values go: to
  the person's browser, with `Cache-Control: no-store`. The console shows them there once, under the
  call, to copy, whether or not the conversation can be read again just then (a read that fails
  keeps the last one on screen, with its error, and nothing on it acts until a read comes back).
  Values answered while another conversation is on screen wait for theirs: the console says
  where they are, and shows them when it is opened. Values answered once the person has switched
  team wait in the conversation of the team before: the console names that team, to switch back
  to and open it. Values answered once the assistant was closed (Ctrl/Cmd+J) wait for it to be
  opened again, and a notice says so. The conversation keeps
  `[issued, not kept here]` in their place, and that is all the model is sent. The values are not
  stored, published or logged; the audit log records the change (who, which action, when) without
  them. Another view of the conversation (a reload, or the conversation opened again after
  leaving it) shows the label. Closing the assistant does not drop the values on screen: opened
  again in the same page, the conversation shows them until Done or until another conversation
  is opened. A conversation that is gone is closed once its values are done with, and switching
  team closes the one open.
- A confirmation names the message it answers (`message`) and is taken once: sent again, or twice
  at once, it issues nothing more (`409`), and it never answers a later message. The message that
  waits is the newest one waiting after the last one confirmed or declined: a call an older turn
  left waiting is never offered, and confirming it is refused (`409`). The calls run as
  the person confirming, with the role they hold then: a permission lost since the call was asked
  refuses it, and nothing is issued. Working out what the person may do comes before the
  confirmation is taken, so if it fails the call still waits. In the console, "Do it" and "Don't"
  wait while a confirmation runs; the conversation picker does not. A confirmation taken in
  another tab, or before the page was read again, shows as being carried out, and the message
  box waits for it: a message sent meanwhile is refused (`409`, the confirmed action is still
  being carried out).
- Once a call has run, a step after it that fails (keeping its answer in the conversation,
  handing the conversation back to the model) does not lose its values: the confirmation still
  answers them, once, and the error is logged without them. No further call of that confirmation
  runs. After any failure once the confirmation is taken, a conversation still waiting for it is
  handed back: each call left without an answer gets one saying what became of it (it ran and its
  answer was not kept, with `[issued, not kept here]` when it showed values once; its action
  answered an error, so it may have done part of its work; it did not run, because it was refused
  or never reached; or the person declined it),
  the conversation says what went wrong, and it takes the person's next message. When none of
  that can be kept, the conversation is handed back all the same, saying nothing. One that moved
  on meanwhile (its next turn queued, or a new call of that turn waiting for its own
  confirmation) is left as it is; a call an older turn left waiting does not count. If nothing
  ran, the confirmation answers the error. The model
  is sent one answer for every call: the conversation's first, or one saying none was kept, since
  a model refuses a call it has no answer for, and a second answer to one call.
- What a conversation keeps of a failure (a confirmation's, an action's that a call ran, or a
  turn's whose model call, billing check or tools failed) is what the API answers with, never the
  internal text behind it, a database's own words among them: the model is sent it on the next
  turn.
- A confirmation, once taken, runs to its end in a task of its own: a request that is gone (the
  page reloaded, a proxy stopped waiting) does not stop it half way. The values its calls issued
  then wait for the person's next read of that conversation, which shows them once, with
  `Cache-Control: no-store`, as the confirmation's answer would have. They wait in the server's
  memory only, for 15 minutes at most, and are never stored. A server restart loses them, and so
  does a read served by another server process: the values wait in the process that ran the
  confirmation.
- While a confirmation runs, it renews a lease on its conversation, every minute
  (`lease_every_secs`), for 15 minutes at most (`max_run_secs`), and never waits on its own steps
  to do so. If its task is gone (the server stopped between taking the confirmation and handing
  the conversation on, or every try of the hand-back failed), or its action has not returned by
  then, a sweep (`assistant.sweep`, every minute) hands the conversation back once its lease is
  five minutes old (`swept_after_secs`: at least two renewals and ten seconds more, for a renewal
  that waits for a database connection; each setting is a day at most): each call left
  without an answer gets one (it may have run, so check before doing it again, with
  `[issued, not kept here]` when its action shows values once; or it was declined), and the
  conversation says the confirmation did not finish in time and may still be running, so check
  what it did before doing it again. An action past `max_run_secs` is not stopped: it runs on
  alone after the hand-back, and if it returns, the values it issued go to its request if that
  still waits, or else wait for the person's next read of the conversation, as above. The sweep
  skips a conversation a step is writing to, and looks at it again on its next run. A
  confirmation still running is not taken over while it can renew its lease; one whose renewals
  all fail for the whole bound (the database refusing them, say) is handed back as if its task
  were gone. Each step after the confirmation was taken (keeping a call's answer, queueing the
  next turn, handing the conversation back) writes only while the conversation still waits for
  that confirmation and has taken no message since, other than its calls' answers. So a step that
  comes after the sweep adds nothing, even once the person has asked again and a new confirmation
  waits.
- If the confirmation's answer never reaches the browser and no read takes its values (the
  connection drops after the answer has left, or one of the cases above), its values are lost.
  Where the call's answer is, the console says the
  value is not kept here (that it was shown once only when this view showed it) and how to get a
  new one for its kind: rotate a deploy or source hook, create a registry hook again (it replaces
  the first), roll an access token, rotate a server's token (an adopted server's too, for a new
  install command), or create another node token and revoke the lost one. A rotate ends the lost
  value at once. A workflow's webhook secret is never in `flows.save`'s answer: it is revealed
  once over REST.
- What the model answers and what a tool answers are kept with the same scrubbing as a person's
  message (below).
- Its instructions say never to ask for a credential or repeat one, and to send the person to the
  connect form.
- A message a person types into the chat has anything shaped like a credential replaced by
  `[redacted:key]` before it is kept or sent to the model, and so do the model's words and each
  tool's answer. That covers:
  - known token prefixes, among them DigitalOcean's `dop_v1_`;
  - the platform's own keys, each by its whole shape so an id with a like prefix is kept: `one_`
    and `oned_` API keys, `onej_` job tokens, `odh_` deploy hook tokens, `wfs_` workflow hook
    secrets, `whsec_` webhook secrets, `etlp_` inference tokens and `etie_` enrolment tokens;
    and `odhs_` deploy hook signing secrets, `oswh_`
    Git hook secrets, `orgh_` image hook URL tokens (inside the URL too), `oenr_` server and
    agent enrolment tokens, `osrv_` server tokens, `olog_` log ingest tokens and `otrc_` trace
    tokens (a value with no prefix keeps working); and `osin_` sign-in link tokens, inside the
    link too (a link with no prefix works until it expires, 15 minutes after it was requested);
  - an access key id, a JSON Web Token, a private key and a URL's password.

  Each prefix above, an access key id and a JSON Web Token are found in encoded text too: in a
  link that a mail filter percent-encodes into its own, also when that link is encoded again, up
  to five times in all (a wrapped link wrapped again), and in a mail's quoted-printable source.

  A credential with no recognisable shape (a plain random string) is not caught: connect an
  account from the console, the API or the CLI. Nor is a key cut in two, as a long link wrapped
  across two lines of a mail is: each half is too short to be a key's shape.

  The platform's values that keep no prefix, and why:
  - session tokens: they live in an HttpOnly cookie that only the browser sends; no page, answer
    or email shows one;
  - the `state` and PKCE verifier of a sign-in through a provider: the state rides in the
    provider's redirect and in a ten-minute cookie bound to the browser, the verifier never leaves
    the server except to the provider's token endpoint, and both are used once;
  - the CLI's device flow: the device code stays with the CLI; the user code (`XXXX-XXXX`) is
    shown to the person on purpose and does nothing until a signed-in person approves it;
  - MCP OAuth codes and refresh tokens, SSO state, nonce and verifier, the console's relay token,
    the tasks callback token and the webhook secret a Git host plugin registers with its host:
    values passed between programs, never shown to a person;
  - invitation tokens: shown to a person, in the invitation email, but accepting one needs a
    session for the invited address, so the token alone lets no one in.

  The one-time **sign-in link** token is shown to a person too, in the sign-in email, and it
  alone signs in. It carries its prefix (above), so a link pasted into the
  chat is kept with its token as `[redacted:key]`.

| Route | Action | Permission |
|---|---|---|
| `GET /v1/accounts/providers` | `accounts.providers` lists persistent providers and one-time previews separately | `accounts:read` |
| `POST /v1/accounts/preview` | `accounts.preview` reads one inventory without saving it | `accounts:connect` |
| `POST /v1/accounts` | `accounts.connect` | `accounts:connect` |
| `GET /v1/accounts` | `accounts.list` (`provider`, `state`, `all=true` for disconnected ones, `limit`, `cursor`) | `accounts:read` |
| `GET /v1/accounts/{id}` | `accounts.get`, with the calls made this hour | `accounts:read` |
| `POST /v1/accounts/{id}/verify` | `accounts.verify` | `accounts:connect` |
| `POST /v1/accounts/{id}/scan` | `accounts.scan` (through `discovery.scan`, as you) | `accounts:connect` |
| `DELETE /v1/accounts/{id}` | `accounts.disconnect` | `accounts:connect` |

Every action is also on `/v1/actions` and MCP. Refusals are problem documents with a `reason` and
`retryable`. Events on the topic `accounts:<workspace>`: `accounts.connected`, `.verified`,
`.degraded`, `.revoked`, `.disconnected`, `.erase_failing` (id, provider, name, state, time).

## States

| State | Meaning |
|---|---|
| `ok` | the credential works and reads what it read when connected |
| `degraded` | it works but reads less than before (a scope was removed) |
| `revoked` | the provider refuses it: scans stop, and the person who connected it is told |
| `disconnected` | a person disconnected it: its credential is erased (every version) |

`accounts.verify` checks a credential again; `accounts.verify_all` does it for every connection each
night, oldest verification first. A nightly run works for at most **four minutes** (under the job
queue's five-minute claim, so the queue never hands it to a second worker while it still works)
and the next run continues where it stopped; it **claims** each connection before calling the
provider (a claim lapses after ten minutes), so two runs, on one server or on several, never
verify the same connection at once; and it takes each verification's calls (one verify, one probe
per kind) from the connection's hourly budget first: a connection whose budget is spent waits for
the next run.

**Disconnecting** erases the credential from its backend and stops scans; what was found, and
anything adopted or imported from the account, stays. The answer's `credential_erased` says
whether every field is gone with every version; when it is `false` (the backend failed, or it
answered that it cannot erase versions), `credential.erased_at` stays empty, the current values are
deleted where the backend allows it, and `accounts.prune` retries each day. A connect that stopped
half way (its row `pending`) is removed with its credential after an hour by `accounts.prune`. A
prune run tries each such connection at most once, those never tried first, then those tried
longest ago, so connections whose erase keeps failing never keep the others waiting.

Failed erases are counted. After **three** (three daily runs in a row: past a restart, a deploy or
a backend's maintenance window) the connection shows `credential.erase_failing: true` with
`credential.erase_failures`, it is listed by `accounts.list` even when it is `pending` or
`disconnected` (an admin must look at its backend), and one `accounts.erase_failing` event and
audit entry go out; later failures add none. The prune keeps trying each day.

On `openbao`, erasing deletes the value's KV v2 metadata (every version). OpenBao answers that
request with `204` whether or not the value existed, so erasing twice is no error; a `404` means no
KV v2 engine serves the mount there (a wrong mount or namespace) and is an error, never an erase.
The plugin reads its mount's details when the server starts (`sys/internal/ui/mounts/<mount>`):
on a version 1 engine that delete also answers `204` and the value stays. It refuses to start only
on a definite answer: a `200` naming another engine or version 1. When OpenBao cannot say
(unreachable, no answer within 10 seconds, sealed, a `403`, a `404` from a proxy or ingress in front
of it, the Kubernetes login failing), the server starts with a warning in its log. Writing and
reading go on as before. Deleting and erasing answer an error and send nothing until the mount is
known to be "KV version 2" (an erase waits for the next prune). Each delete and erase checks again.

Writes teach the plugin about the mount too, by their own answers; it never touches a secret, or
writes anything of its own, to find out. Each write is sent exactly as before, and its answer says:

- KV version 2 answers a write with the version it made (`200`, `data.version`): the mount is "KV
  version 2", and deleting and erasing go through with no read of `sys/`.
- A success without a version (`204`, or `200` with warnings only) is what a version 1 engine
  answers, and what something in front of OpenBao that drops the answer's body gives. It does not
  say "version 2": deleting and erasing stay refused (each reads `sys/` again), and the log says so
  once with what to do. The value is stored as before: a version 1 engine keeps it at the literal
  `data/…` path, where reading finds it. No write is refused for this, and no secret's path is
  deleted.
- An error (a refusal, a `404`, a `5xx`, no answer, a body that cannot be read) says nothing; the
  write answers the error, as before. Whatever the next write's answer says settles it.

Each write waits only for its own answer: with OpenBao not answering, every write fails after its
own 15 seconds, none waits behind another. That holds under Kubernetes auth too. When the OpenBao
token has expired, one login is made at a time: every write that needs a token while it runs waits
for that login instead of starting its own, and the token it gives is kept for the writes that
follow. A write waits for it no longer than its own 15 seconds from its start, so with the login
not answering each write fails after its own 15 seconds as well. A failed login is not kept: the
next write starts a new one, and a write that was waiting for a login that failed tries once more,
within its own 15 seconds.

A write answered `404` is an error: no engine serves the mount there. Only a **definite** answer
stops writes: a read of `sys/` that names another engine or version 1, at start (the server does
not start) or later, for example after a start while OpenBao was sealed. Every write, delete and
erase is then refused, sending nothing, until the mount is a KV version 2 engine and the server
restarts. (The other definite answer is "version 2": a read of `sys/` saying so, or a write
answered with its version.)

Behind a proxy that blocks `/v1/sys/`, an operator can assert the version with `"kv_version": 2` in
the plugin's settings (the only value taken). Deleting and erasing then go through at once, before
any write. **Assert it only for a KV version 2 mount:** on a version 1 mount a delete then reports
success and destroys nothing, and an erase reports the credential gone while it stays. The first
write answered with a version confirms the assertion; one answered without a version does not
overrule it (a version 2 mount behind something that drops a write's answer is what the assertion
is for), and the log warns once. A definite answer still wins: a mount that answers "version 1"
at start keeps the server from starting.

## Scans of an account

A scan reads each kind the credential may read, page by page, **one kind after another**, and only
with list calls. It keeps to:

- 5,000 objects (then the scan is marked truncated), 90 seconds in all, 15 seconds per call;
- **half of the provider's hourly rate** per connection (calls are counted per hour): past it, the
  kind stops (its report says `budget`) and the rest waits for the next hour;
- the provider's `Retry-After`: up to 10 seconds is waited once per kind; a longer wait ends the
  kind and keeps the connection out of scans until then;
- a transient failure is tried twice more (after 1 and 4 seconds).

Each kind is one probe report of the scan. A kind that did not list completely (failed, skipped, out
of time or budget) never makes its items gone; an item missing from two complete scans in a row is
gone, as on servers. A refused credential turns the connection `revoked`.

Before each page of each kind, and once more before discovery keeps anything, the scan reads its
connection again: one disconnected (`404`), revoked, or whose credential was replaced (its backend,
fields, method or account changed) since the scan began stops the scan with no further call to the
provider and no item kept.

## Adopting a server

A server an account holds (an item of kind `cloud.server`) can become a server of the workspace:
`accounts.adopt_server`, `POST /v1/accounts/adoptions`, with `accounts:connect` (on REST, the CLI,
MCP and the assistant, where it waits for the person's confirmation, since its answer can show a
token once: the confirmation's answer shows it). Name it by its
found item (`item`, `dsi_…`) or by `connection` and `native_id`, and say how its agent gets there:

- `method: connect`: the answer shows the server's token and install command **once** (they are
  kept nowhere; run the command on the machine);
- `method: ssh`: One installs the agent over SSH. Give `ssh.user` and `ssh.private_key`, and
  `ssh.host` unless the machine has a public address at its provider (its IPv4 address, else its
  IPv6 one, as the console fills in); optionally `ssh.port`, one
  jump host (`ssh.jump`: `host`, `port`, `user`, reached first with the same key) and the host key
  the machine must present (`ssh.host_key`: its fingerprint as `ssh-keygen -l` prints it,
  `SHA256:…`). **Without `ssh.host_key`, the first host key the machine presents is trusted** and
  pinned for later connections, and the answer's `warning` says so: give it whenever you can read
  it from the machine (its provider's console shows it, for example). The key goes to `compute`,
  which seals it as for any server's SSH bootstrap; the `accounts` plugin keeps nothing of it. One
  sets the server's SSH access (`compute.servers.ssh.set`), then starts its bootstrap
  (`compute.servers.bootstrap`), as the person.

  **The key is forgotten once the adoption ends.** When it joins, or expires, and the bootstrap has
  finished (its last step, after the agent linked, still connects with the key to remove the spent
  enrolment token from the machine), `compute` forgets the key (`compute.servers.ssh.forget_key`,
  run by the platform), unless you asked to keep it with `ssh.keep_key: true` (to repair the
  machine over SSH later: forget it yourself then). `compute` keeps a server's key while any
  bootstrap or key rotation of the server runs or waits, however it was started (by hand, or
  again after a failure), and answers `409` meanwhile, naming that program and how to end it
  (`programs.cancel`); the adoption asks again every 15 seconds. Past the adoption's 24 hours it
  stops asking, and the key stays until you forget it: the audit row
  `accounts.adoption_key_kept` and the watch's outcome (`key: kept`) say so. By default
  One holds an uploaded key no longer than it needs it, since a key it holds is one more place it
  can leak from; the machine keeps whatever its `authorized_keys` holds.

What happens, in order:

1. A machine adopted already (an adoption not `expired` or `released`) answers `409
   already_adopted`, naming that adoption, with no call to the provider. The machine is the same
   through every connection of the workspace to the same account at the provider: an account
   disconnected and connected again adopts its machine once. Another workspace's adoptions are
   never read: each workspace adopts through its own connections and learns nothing of another's.
   While that adoption waits for its agent, the answer also says how to finish it: a new token for
   its server (`compute.servers.token.rotate` with `unless_linked_before: true`) for `connect`, or
   `compute.servers.ssh.set` then `compute.servers.bootstrap` for `ssh`. Whether a machine is
   adopted, and which server it is, is read from the adoptions only: never from a server's labels
   (anyone who may change them can set one) nor from its `provider_ref` (a caller sets it). An
   adoption whose server was removed is `released` first (below), and the machine is adopted as a
   new one; when `compute` cannot say whether that server still exists, the adoption stays and the
   answer is `503 compute_unavailable` (retryable).
2. The connection's wait and its budget, as for scans. While a provider's `Retry-After` keeps the
   connection waiting (`not_before`) the answer is `503 provider_unavailable`, and once half the
   provider's hourly rate is spent on the connection it is `429 budget_spent`. Both are retryable,
   say when to try again, and call nothing at the provider. The adoption's call counts in the
   connection's budget.
3. The provider describes the machine afresh: it must still exist (`404` otherwise).
4. `compute.servers.create` makes a **`byo`** server, with `provider` and `provider_ref` naming the
   machine and the labels `one.ever.co/account` (and `one.ever.co/provider-ref`). It is named
   `name`, or after the provider and the machine's id (`digitalocean-4242`): not after the
   machine's name at its provider, which can change between two tries. Its request key is the
   connection and the machine, and everything it is sent comes from those, so asking again after
   a failure gives back the same server. Being `byo`, **removing it from One never touches the
   machine at its provider**. The `accounts` plugin itself never removes a server or a machine.
   `compute` refuses (`409`) a machine that is already one of the workspace's servers the platform
   made (a `cloud` or `managed` server with the same `provider` and `provider_ref`, which the
   platform set), naming that server: one machine is never two servers. Two adopts of one machine
   at the same time take turns from the check of step 1 to step 5, so they make one adoption.
5. The adoption (`asl_…`), its event `accounts.server_adoption_started` and an audit row are
   written together, with the program `accounts.adopt_watch`.
6. The answer: the adoption, the server, its node target, for `connect` the token and the command,
   and for `ssh` without a host key the `warning`.

**If a try stops part way** (the server process dies, the connection drops), asking again with the
same input is safe:

- stopped before the server was made: the next try adopts the machine;
- stopped after the server, before the adoption: the next try gets the same server (`repeated:
  true`) and goes on. For `connect` the first token was never shown, so the server is issued a new
  one, but only while its agent has **never linked** (`compute` judges it from the server's own
  record, under a lock on the server). A server whose agent has linked before keeps its token,
  since a new one would cut that agent off: the answer then has no token, and its `next` says why
  and what to do (start the agent again; if its token is lost, rotate it on purpose);
- stopped after the adoption: the next try is `already_adopted`, and says how to finish it (above).

The watch looks every 15 seconds whether the server's agent is linked. When it is, the adoption is
`joined` (event `accounts.server_adopted`) and the account is scanned again: from then on the
machine's item carries `one_node`, the server in One. A provider can never set `one_node` itself.
A failed SSH bootstrap, or 24 hours without an agent, makes it `expired` (event
`accounts.server_adoption_expired`); the server stays for you to remove, and the machine can be
adopted again.

**Removing an adopted server** (in `compute`, as any server) releases its adoption: it becomes
`released` (event `accounts.server_released` and an audit row, written together), its item no
longer carries `one_node`, and the machine can be adopted again, as a new server. The `accounts`
plugin notices when `compute` announces the change of the server's node target
(`compute.targets_changed`), at the account's next scan, or when the machine is adopted again,
whichever comes first. It asks `compute` whether the server is gone (through the target directory,
within the workspace); an answer it cannot get never counts as gone.

`GET /v1/accounts/adoptions` (`accounts.adoptions.list`, by `connection` or `state`: `waiting_link`,
`bootstrapping`, `joined`, `expired`, `released`) and `GET /v1/accounts/adoptions/{id}`
(`accounts.adoptions.get`) show them, with `accounts:read`. The table also allows the state
`mismatch`, for an agent that links from another machine than the one adopted. `compute` now
announces that (`compute.server_ref_mismatch`), but `accounts` does not act on it yet: nothing
writes `mismatch`, so the list does not offer it.

The watch sees an agent linked to this server process. With several replicas, an agent linked to
another replica is not seen until spec 025 routes between them: that adoption expires, and its
server stays and works.

## Importing a project

An import makes a project you run at another platform a Git deploy in One, with its answers filled
in. The source is a project a connected account holds (its `app.project` item) or that platform's
project file. Nothing at the source changes: the provider is only read, and the project keeps
running there until you stop it. No domain is moved and no data is copied; each answer says so in
`not_done`.

Planning reads the source and makes nothing:

```http
POST /v1/accounts/imports
{ "item": "dsi_…", "overrides": { "project": "shop", "environment": "production",
  "resource": "web", "target": "tgt_…", "ref": "main" } }

POST /v1/accounts/imports
{ "file": { "name": "fake-platform.json", "content_base64": "…" } }
```

The item is described afresh (one call from the connection's hourly budget, without variable
values). A file is decoded in memory (at most 1 MiB), hashed and dropped: only its name and its
SHA-256 are kept. The importer that reads the item's kind or the file's name maps it (`422
no_importer` when none does). Its answer is the Git deploy flow's own input (`flow_input`:
repository, ref, root, project, build and start commands, each variable by name with
`given`, domain `generated`), the **findings** (blockers, then warnings, then the rest: a variable
that needs a value, a command left out because it holds what looks like a credential, a custom
domain to move, what One detects again), what has **no equivalent** in One (`unmapped`), the
variables (name, `secret_like`, `has_default`: never a value, a default's either), and
`values_copyable` (the provider gives variable values). When the Git deploy flow is installed, it
plans the input as you and its plan is `deploy_plan`; without it, the finding
`deploy_flow.unavailable` says the import needs it. The row is kept `planned` with `plan_hash`, the
SHA-256 of the flow input and the deploy plan's own hash (`accounts:import`).

Applying confirms the plan:

```http
POST /v1/accounts/imports/aim_…/apply
Idempotency-Key: <key>
{ "plan_hash": "…", "values": { "DATABASE_URL": "…" }, "copy_values": false }
```

The source is read and planned again (a file import is given its file again, the same one); a
plan that changed is `409 plan_changed` with the new plan in `plan`, which the import now keeps, so
you confirm that one. Each variable takes the value you give, else the provider's when
`copy_values` (read in the same call), else the source's default; a variable left without one, or a
blocker, is `422 plan_blocked` with the findings. Values are held in memory for that call only:
they go to the deploy flow, which keeps them sealed until it sets them, and to no row, event,
audit entry, log line or answer. The import is then taken (`applying`) for the account applying
it, and the deploy flow creates the project, as you, with the import's id as its idempotency key;
the answer is `202` with the import (`applying`) and its flow. A refused create gives the import
back (`planned`); a `plan_changed` is asked once more under the same key first, since another try
of the import (a resend finishing it) may have made its flow meanwhile, which then answers. Taking the import, the create and recording its flow run to the end even when
your request goes away. The same key and body answer the same import; the same key with another
body is `409 idempotency_mismatch`, and an import applied once is `409 import_state` (plan it again
to import once more). The assistant may show you a plan but never applies it (`403`): apply it
yourself. An import follows its flow: `applied` when the flow succeeds (also after a retry of a
failed flow), `failed` when it fails. A planned import not applied within 7 days is `discarded`.

**An apply that stopped part way** (the server restarted after the import was taken, before its
flow was recorded) is finished by the account that took the import: it sends the same body again,
with or without its key. First the deploy flow is asked, as that account, which flow the import's
key made (`deploy-flow.list` with `idempotency_key`); when it made one, that flow is recorded and
answered without reading the source again, so a connection revoked or disconnected since, a
provider that does not answer or a spent budget does not hold the import. Otherwise the source is
read again for the values, and the deploy flow is given the input and deploy plan hash the import
kept, never a plan made again (the flow may already have made the project, which changes the
plan), so it answers the flow it made, or makes it now. A `plan_changed` from the deploy flow is
asked once more under the same key (a first try still running may have committed its flow
meanwhile, which then answers); a second one gives the import back (`planned`), since nothing was
made then, unless another try recorded its flow meanwhile, which is then the answer. After any
other refusal it stays `applying` for the next try. Anyone else, or another body, is `409
import_state`: here a key is the workspace's, but the deploy flow keeps each caller's keys apart,
so only the account that took the import finds its flow. Until that account sends it again, such
an import stays `applying`, even after its flow ended: the flow's end names a flow the import has
not recorded.

`GET /v1/accounts/imports` lists the workspace's imports, newest first (`connection`, `state`,
`limit`, `cursor`), and `GET /v1/accounts/imports/{import}` shows one with its plan
(`accounts:read`); `claimed_by` names the account applying it. Events on the workspace's topic: `accounts.import_planned` (also when a plan
changed, or a refused create gave the import back), `.import_started`, `.import_applied`,
`.import_failed`, `.import_discarded`.

## The console

**Infrastructure → Connected accounts** (`/accounts`, `accounts:read`) lists the team's
connections: the account's name (a link to what it holds), the provider and its family, the
state in words (Connected, Reads less than before, Refused by the provider), with what to do
about it under it, the last scan ("scanning now" while one runs, "failed …" when it failed) and
the number of things a finished scan found. Without `discovery:read` (or while discovery cannot be
read), the last scan and the count are dashes. The list follows the live topic
`accounts:<workspace>` and, with `discovery:read`, `discovery:<workspace>` (the stream refuses a
topic its member may not read); discovery tells of a scan when it ends, so a
scan started after the list was read shows there once it ends. A disconnected account is listed only while
its credential could not be erased, which it says, and offers no Disconnect. **Connect an
account** (`accounts:connect`; also `?connect=1` and the command palette, for who may connect)
opens a dialog: the
providers by family (Cloud, Platform, DNS), then the chosen one's methods as tabs, each with the
fields the provider describes. A secret field is typed password-style; a field that spans lines
(a key file) is a text area that also takes a dropped or chosen file, read in the browser. A
secret that spans lines is hidden once it is in (pasted or read from a file at once, typed once
the field is left): the dialog shows how many lines it holds, and **Show** reveals it. **Show** is
pressed while the key is in sight, typed or shown, and pressed again it hides it. When the
providers cannot be read, the dialog says so with **Try again**. The
scopes the credential needs are shown under the fields, with "One only reads with this
credential". **Verify and connect** sends the fields once; the provider checks them before
anything is saved. Once sent, a connect cannot be stopped: Cancel, Escape and the method tabs
wait until it is answered. A refusal says what to fix: the credential's fields are marked when the
credential was refused, malformed or may read nothing (a hidden key says to show it to check it,
and when it is the first field the focus goes to its **Show**), and **Retry** is offered when the
provider, the secrets backend or the connect limit refused it. Once connected, the dialog names
the account at the provider (its name there, beside the name in One), shows what the credential
reads and what it may not, and **See what it holds** opens the account's Found page. The values
live in the dialog until it closes, however it closes (the browser's Back too; a connect on its
way is answered first), and are kept nowhere else. **Disconnect** (the row's menu) asks for the
account's name first.

**The account's Found page** (discovery's page of the place `account.<provider>/acc_…`) groups
what the account holds: Servers and machines, Data, Network, Zones, Projects. At its head, the
account's card: the provider and the account there, the state, when it was last verified (the
age moves on while the page stays open), what the credential reads, **Verify** and
**Disconnect**, and "Read-only: nothing at the provider is changed". The page's own **Scan now**
scans the account (through `accounts.scan`'s same discovery scan), so the card has no second
button for it.

- A server (`cloud.server`) has **Adopt** (`accounts:connect`) while it is not adopted and not
  gone, and once adopted a **Node in One** chip that opens the server. Adopt opens a sheet with
  two ways: **Paste a command** adds the server and shows the install commands once (Docker, the
  Ever One binary, the agent alone), each with a copy button; **Over SSH** takes the host (the
  provider's public address, its IPv4 address else its IPv6 one, filled in), the user, the port,
  the private key (pasted or read from a file, then hidden: its number of lines, and **Show**), an
  optional host key fingerprint, and whether to keep the key for SSH
  repairs. Once an adopt is sent, the sheet stays open until it is answered (Cancel, Escape and
  its close button wait), since the answer may carry the commands shown once. An adopt asked again
  after a try stopped part way says it is the same server, not a second one; when that server's
  agent has linked before, no new command comes, and the sheet says what to do instead (`next`).
  The sheet then follows the adoption on the live topic `accounts:<workspace>` (read
  every 5 seconds while the live stream is down) until it ends: joined (with a link to the
  server), expired, released, or linked from another machine (`mismatch`). It stays open while
  the page reads its list again, the server becoming a node included, so it can say the agent
  joined. While One installs the agent over SSH it links the installation's operation. Removing
  the node later never deletes the server at the provider.
- These actions show in an item's details panel too, as on its row.
- A project (`app.project`) has **Import** (`accounts:import`): the import is planned (nothing is
  created) and its plan shown in a sheet, which links the import's own page. Once an apply is
  sent, the sheet stays open until it is answered (Escape and its close buttons wait), since the
  answer links the deployment and the sheet opened again would plan a second import.

**An import** (`/accounts/imports/aim_…`) shows its plan: the source (project, repository,
branch, root, and the install, build and start commands the plan holds), the blockers (the
importer's and the deploy plan's, each with its fix; one that needs a Git host connected links
the Git connections page), what One will create (the deploy flow's plan), the variables with what
each needs (a value, its default, or copied from the platform when its values can be copied and
the switch is on), a value field per variable (password-style for one that looks secret) with
**Generate** (32 random bytes made in the browser), the domains to move (One never moves a domain
by itself), the warnings (the deploy plan's too) and notes, what has no equivalent here (with a
link to [the importers](#importers)) and what One leaves to you. With the copy switch on, the
values go straight to the team's secrets and are never shown: the fields hold none, **Generate**
waits, and no value typed before is sent (a value sent would win over the copied one).
**Import and deploy** waits while a blocker or a variable without a value is left, and says why
beside it. It is sent under one idempotency key per plan, so a second press or a resend of the
same apply makes one import; a changed plan (`409 plan_changed`) is read again from the import,
the values typed kept, and applied under a new key; one refused because the import was taken
elsewhere (`409 import_state`) reads the import again. Once the import is past `planned` (this
apply, another member's, or an apply whose answer was lost), the page keeps none of the values
typed (a refusal keeps them, to send again), links the deploy flow's page and shows the import's
state as each read of it says, up to its end. While the live stream is down, an import that may
still move on (`applying`, or `failed`, which a retried flow can still apply) is read every 5
seconds, for 10 minutes at most in one state (the stream tried again and failing again, or
coming back for a moment, does not start the count over); then the page offers **Read it again**.
An import
whose apply stopped part way says that whoever applied it finishes it with
`ever-one import project aim_…` and the same values; never while the page's own apply
is on its way, since the import is taken before its deployment is made. Without
`accounts:import` the import's page shows the plan read-only: the variables and what each needs,
but no value field, no project file to give and no **Import and deploy**, and a line saying
importing needs `accounts:import`.

**Import a file** (`/accounts/imports/new`; also the command palette, for who may import; opened
by its address without `accounts:import`, the page says so and links back to the list instead of
showing the form) plans the import of another platform's project file, dropped, chosen or pasted
(1 MiB at most), and opens the import's page; a plan answered after you left the form leaves you
where you went. The file is sent again with the apply, so the import's page keeps it in memory
(never in storage) while it is open, the import is planned and the team is the same; after a
reload, back on the page later or after a team switch, it asks for it again.

## The CLI

`ever-one accounts …` and `ever-one import project …` run the same actions on a running platform,
as the account of `ONE_API_KEY` at `ONE_URL` (as `ever-one call` does):

```sh
ever-one accounts providers                     # how each provider connects; secret fields marked
ever-one accounts list [--provider fake] [--state ok] [--all] [--limit 50] [--cursor …]
ever-one accounts get acc_…                     # JSON, with the calls made this hour
printf '%s' "$TOKEN" | ever-one accounts connect fake --field account=small --field token=-
ever-one accounts verify acc_…
ever-one accounts scan acc_…
ever-one accounts disconnect acc_… [--yes]
ever-one accounts adopt dsi_… [--ssh root@ --key ~/.ssh/id_ed25519] [--no-wait] [--yes]

ever-one import project dsi_… --plan             # the plan only
printf '%s' "$DATABASE_URL" | ever-one import project dsi_… --var DATABASE_URL=- --yes
ever-one import project fake-platform.json --project shop
ever-one import project aim_… [--key …]          # apply an import planned before, or finish one
```

- **Secrets come from standard input only.** A field the provider marks secret (`accounts
  providers` shows which) is given as `--field NAME=-` (`--token-stdin` for `token`), and a
  variable's value as `--var NAME=-`: the one value standard input holds, piped, its line end
  dropped. Typed on a terminal it would show, so a terminal is refused. A secret field given as
  `NAME=VALUE`, which shows in the process list and the shell's history, is refused before the
  connect is sent, without repeating it; so is a command line the parser does not take (a
  mis-split `--field NAME value` makes the value an argument of its own). `adopt --ssh` reads the
  private key from its file. None of them is printed, logged or put in an error.
- `connect` reads the provider's description first and checks the request against it: every field
  of the method, no other. `--json` prints the answer as it came.
- `adopt` asks first unless `--yes`, prints the install command once, as the platform answers it
  (without `--ssh`), and follows the adoption until it joins (`--no-wait` stops after the answer).
- `import project` plans the import, or reads one planned before (`aim_…`), shows the plan (the
  source, what One will create, the variables by name with what each needs, the findings, what has
  no equivalent, what it will not do), asks unless `--yes`, applies it with an idempotency key
  (`--key`, or one it makes and prints) and follows it until it is `applied` or `failed`. `--plan`
  stops after the plan, also on an import that is applying (the command says how to follow it);
  `--json` prints the plan, then the import, and the plan alone whenever this run applies nothing
  (an import applied before among them; the findings an error points at are in it). A changed
  plan is shown and not applied: run the command again with the `aim_…` it names. Only a run on
  the import's `aim_…` with the same `--key` and values answers the same import; a `dsi_…` or a
  FILE plans a new import each run. A project file's import needs the file again to apply
  (`--file`), since it is never kept. An apply that stopped part way is finished by sending it
  again with the same key and values: the command says so.
- Following an adoption or an import, a `429` or a `5xx` is tried again (five in a row at most);
  another refusal stops the follow and says how to read or follow it again.
- Standard input holds one value, so an import with several secret variables takes one of them
  from it and the others as `--var NAME=VALUE`. A value
  given as `--var NAME=VALUE` shows in the process list and the shell's history: give secret
  values in the console, through REST or MCP, or with `--copy-values` when the platform's values
  can be copied.

Exit codes: `0` done (`import project`: applied, or applied before; with `--plan`, planned with no
blocker, or applying, which `--plan` does not follow); `1` refused or not confirmed (`import
project`: nothing was applied by this run, so it may run again); `2` an error, the command line or
the environment refused among them (`adopt`: also an adoption that ended without joining; `import
project`: also an apply that was sent and did not end applied, with how to finish it printed).
REST, the CLI and MCP give equal connections, plans and imports, ids and times aside (the e2e
`e2e::accounts::surfaces` checks it).

## What an account provider is

An account provider is a plugin that implements the `account` contract
(`crates/contracts/account`). It says:

- **how a person connects**: one or more methods (`token`, `key_pair`, `service_account`,
  `oauth`), each with the fields it asks for, which of them are secret, and the scopes the
  credential needs for what;
- **who the account is**: `verify` makes one cheap authenticated call and answers the account's id
  and name;
- **what the account holds**: `list(kind, page)` answers one page of one kind, and `describe` one
  object in full.

A provider is **read-only by contract**: it makes list and get calls only, and its tests prove it
on recorded requests. A credential reaches a provider for one call only, in memory; its `Debug`
output prints field names, never values.

## Item kinds

An account's objects become items of the same inventory discovery keeps for servers, so they show
on the same pages and are compared scan to scan the same way.

| Kind | What it is | Facts that may be stored |
|---|---|---|
| `cloud.server` | a server | region, zone, size, vCPUs, memory, disk, architecture, image, addresses, status, created, monthly estimate |
| `cloud.sandbox` | a provider-managed sandbox | status, size, health, access, snapshot availability |
| `cloud.snapshot` | a [snapshot kept by a connected provider](#snapshots-in-connected-accounts) | source type and ID, region or regions, dates, status, architecture, size with unit, minimum disk |
| `cloud.volume` | a block storage volume | region, size, file system, attached |
| `cloud.address` | a reserved address | address, family, region, assigned |
| `cloud.firewall` | a firewall | inbound rules (port, protocol, number of sources), number of outbound rules, number of servers it applies to |
| `cloud.balancer` | a load balancer | region, address, forwarding rules, health path, number of targets |
| `cloud.database` | a managed database | engine, version, size, nodes, region, status, standby |
| `cloud.bucket` | an object storage bucket | region, created, versioning, public |
| `cloud.cluster` | a managed Kubernetes cluster | version, region, node pools, API host, high availability |
| `dns.zone` | a DNS zone | name, number of records, name servers, TTL |
| `app.project` | a project at another platform | repository, branch, root, framework, build and start commands, output directory, runtime, variable **names**, domains, last deployment |

Each kind has an **allow-list** of facts: anything else a provider answers is dropped before an item
exists. A database's connection string, a bucket's contents and a variable's value are never
stored, even if a provider forgot to drop them.

## Snapshots in connected accounts

Use **Infrastructure → Connected accounts → Found → Data** to find existing snapshots.
Select one for the source machine or volume, size and dates when known. A snapshot stays
with its provider. That provider sets storage charges, availability and expiry. Ever One
does not download the disk, copy or restore it, renew it, delete it or add rental usage.
Use the provider's control panel for those operations. Disconnecting leaves the snapshot
and its charges in place. Previously discovered rows can remain visible after disconnect.

An operator can enable the inventory separately on each supported connector. The
`snapshot_inventory` option defaults to `false`. Merge just the required entries into
the server's plugin configuration and retain the other settings.

```json
{
  "cloud-contabo": { "enabled": true, "snapshot_inventory": true },
  "cloud-digitalocean": { "enabled": true, "snapshot_inventory": true },
  "cloud-ovhcloud": { "enabled": true, "snapshot_inventory": true }
}
```

Check `ever-one accounts providers --json` for `cloud.snapshot` under your connector's `kinds`. After
enabling this option, verify existing connections to refresh their readable kinds. Replace
`acc_ID` and the provider in these examples with your connection ID and source.

```sh
ever-one accounts verify acc_ID
ever-one accounts scan acc_ID
ever-one discover items --source account.digitalocean:acc_ID --kind cloud.snapshot --json
```

Read the same saved inventory with
`GET /v1/discovery/items?source=account.digitalocean:acc_ID&kind=cloud.snapshot`.
Give an MCP client `discovery:read` and call `discovery__items__list` with these arguments.

```json
{ "source": "account.digitalocean:acc_ID", "kind": "cloud.snapshot" }
```

Follow `next` as `cursor` while keeping the same filters. Use `discovery__items__get` with
the returned item's `id` as `item` for details. Keep cloud credentials out of prompts.
The read permission covers other discovery items in the workspace too. A source filter
only narrows the query. Leave verification and scanning to the operator.

| Connector | Additional access and scope | Interpreting the result |
|---|---|---|
| [Contabo](https://api.contabo.com/) | Allow snapshot reads on the selected tenant's and customer's instances. The first request lists instances and the second tests snapshot access for the first instance. | The key contains the parent instance ID and snapshot ID. Creation and automatic deletion times appear when supplied. No size is inferred. |
| [DigitalOcean](https://docs.digitalocean.com/reference/api/reference/snapshots/) | Include `snapshot:read` and account read access. Every snapshot page checks the connected account identity again. | Droplet and volume snapshots can span several regions. Size in GB is separate from the minimum disk in GB needed for a restore. |
| [OVHcloud Public Cloud](https://eu.api.ovh.com/1.0/cloud.json) | Add `publicCloudProject:apiovh:snapshot/get` on the selected project. | The image record can report GiB for size and GB for minimum disk. The connector does not infer a source ID from a name. |

The inventory uses IDs for names and excludes provider labels, tags, links and disk contents.
Missing fields mean unknown. Check the last scan before relying on the list. Timeouts,
permission failures and incomplete pages can leave older entries visible. The same
[scan limits](#scans-of-an-account) apply across all kinds. Contabo also limits a traversal
to 1,000 parent instances and 5,000 snapshots per parent. It needs one read per additional
parent page or snapshot page, even for an instance with no snapshots. A large account can
exhaust the time or call budget before the end.

## An account as a discovery source

Each provider's accounts are one discovery source, `account.<provider>`; each connection is one place
(the place's id is the connection's). Discovery scans a place of an account source at most **once an
hour** on its own (the longer of the workspace's scan period and the hour: providers rate-limit, and
an account changes slowly); a person can scan on demand.

## Lending a credential to another plugin

A connection's credential has one owner, the `accounts` plugin, and one copy, in its secrets
backend. Another plugin that needs the credential borrows it through the `CredentialLender` slot of
the `account` contract, for one purpose and one piece of work, and keeps no copy. The one purpose
so far is `compute.cloud_account`: a cloud account in `compute` that names a connection. **Nothing
borrows yet**: `compute`'s cloud accounts arrive with H27.

Each purpose names the one plugin that borrows for it: `compute` for `compute.cloud_account`. The
server gives each plugin its own copy of the slot, and a copy lends only for its own plugin's
purposes, so the borrower an audit row names is the plugin that asked. Only the `accounts` plugin's
copy installs the lender; another plugin's install is refused and changes nothing.

A lend:

- is made on behalf of the platform itself, for its own work (a reconcile, a scheduled job, a retry
  of the platform's own work), or of a principal that may read the workspace's connected accounts
  (`accounts:read`). For anyone else, a person the workspace's sign-in policy stops included, the
  connection is not found;
- finds the connection in the borrower's workspace only. Another workspace's connection, a pending
  one or a disconnected one is not found;
- lends only for a purpose its provider's family serves: `compute.cloud_account` needs a cloud
  provider's connection. A connection of another family is refused, whether it is `ok`,
  `degraded` or `revoked`;
- lends only a connection that is `ok` or `degraded`. A `revoked` one is unavailable, with the
  reason `revoked`: the account needs connecting again;
- writes one audit row, `accounts.lend`, before the credential leaves. The row names the principal,
  the connection, the borrower, the purpose, the provider and the field names, never a value. A
  lend the lender refuses writes no row, but one `info` log line with its outcome (`not_found`,
  `unavailable` or `refused`), the connection (quoted, as the borrower gave it), the workspace,
  the purpose and the borrower, so a borrower that tries other ids is seen. The slot's own
  refusals come before the lender and write no line: a plugin that is not the purpose's borrower,
  and a lend while no lender is installed.

A disconnect or a revocation that commits before the audit row stops the lend; one that comes after
it waits for the row to be written. A disconnect that commits while the lend reads the credential
(and empties its backend) answers as a disconnect: not found, not a backend failure.

The lender can check only that the connection is the workspace's and that the principal may read
its connected accounts. The borrower does the rest:

- it passes the workspace of the action or job it serves, never one read from a row the caller
  chose, and authorizes its own action first;
- it passes the principal that asked (the person, their API key, the assistant or the workflow
  run). A job or a retry that a person's action started carries that person's principal to the
  lend. It passes the platform only for work the platform started itself: any plugin can name
  the platform, so the lender does not check it, and passing it for a person's work would skip
  the person's check and name the platform in the audit row;
- it borrows once per operation and keeps the credential in memory for that operation only. It
  never caches it and stores it nowhere. A revocation or a disconnect that commits after the lend
  does not recall what was lent; the next operation's lend is refused.

## Cloud providers

A cloud provider plugin (the `cloud` contract) can also list what an account holds through the
optional `inventory` capability. One plugin and one credential then serve both "create machines"
and "see what is there". Every call such a plugin makes goes through its outbound allow-list, with
a timeout and a cap on the size of the answer it reads.

### Boat

The `cloud-boat` plugin lists sandboxes billed to one organization. It is off by default. To
enable it, set `"cloud-boat": { "enabled": true }` in the server's plugin configuration and
check `ever-one accounts providers` for `boat`.

1. Create an [expiring organization key](https://docs.boat.dev/api-keys) with the
   [`account.read` and `sandbox.read` permissions](https://docs.boat.dev/api-keys/scopes).
   Copy the organization's `team_` ID from [GET /orgs](https://docs.boat.dev/api/reference/account/list-organizations).
   Personal wallets and organization names cannot identify a connection.
2. In **Infrastructure → Connected accounts**, choose **Boat** and enter the organization ID
   and key. For the CLI, replace `TEAM_ID` in
   `ever-one accounts connect boat --field organization_id=TEAM_ID --token-stdin`
   and pipe the key in from a secret manager.
3. Open **Found** to review sandbox IDs, lifecycle status and snapshot availability. An MCP
   agent with `discovery:read` can use `discovery__items__list` with source `account.boat` and
   kind `cloud.sandbox`. Keep the key out of agent conversations.

Each scan confirms organization membership and [lists sandboxes](https://docs.boat.dev/api/reference/sandboxes/list-sandboxes)
using the selected ID. The organization can pay for sandboxes created by other members.
Every row must confirm the same billed organization. A missing or mismatched organization
leaves the scan incomplete. Ever One displays the sandbox ID in place of its free-form name
and excludes desktop links, network addresses, email, labels and command data.

Sandbox inventory has no **Adopt** action. It cannot enroll machines, run commands, wake an
archived sandbox or create snapshots. The provider continues billing the organization. When
the key expires, disconnect and reconnect with a fresh key for the same organization.

### Hetzner Cloud

Use **Preview Hetzner Cloud** in Connected accounts to check which servers a project token
can see. Operators enable the `plugin-cloud-hetzner` build feature and set
`{"cloud-hetzner":{"enabled":true}}` in the plugin configuration. Check the `previews` array
in `GET /v1/accounts/providers` for `hetzner`. The plugin is off by default.

1. Select the intended project and [generate a read-only API token](https://docs.hetzner.com/cloud/api/getting-started/generating-api-token/).
2. Enter it in the preview dialog and choose **Preview servers**. Closing the dialog clears
   the results. For the CLI, set `ONE_URL` to your HTTPS installation, configure `ONE_API_KEY`
   and pipe the token from your secret manager into `ever-one accounts preview hetzner --token-stdin`.
   Keep both the token and the returned server details out of logs.
3. Check each server's ID, name, location and size. To manage a server you administer, use
   [manual fleet enrolment](#manual-fleet-enrolment). Revoke the temporary token after use.

Automation can send `provider` set to `hetzner` and the secret in `fields.token` in the JSON
body of `POST /v1/accounts/preview`. For MCP, discover support with `accounts__providers`.
Use `accounts__preview` only when a trusted client can supply the token outside the model's
context and transcript. Otherwise have an administrator use the dialog or CLI. Never paste
tokens in chat.

One reads up to 500 servers in 15 seconds. An incomplete list fails the request. The response
uses `Cache-Control: no-store`. One audits the caller and provider and saves neither the token
nor the server list. A project token alone cannot establish that a replacement token belongs
to the same project. This preview creates no saved connection, scheduled scan or adoption link.

### Contabo

The `cloud-contabo` plugin discovers existing instances for one tenant and customer per
connection. It ships with the server's standard features and is off by default. To enable it,
set `"cloud-contabo": { "enabled": true }` in the server's plugin configuration and check
`ever-one accounts providers` for `contabo`.

1. Use a [Contabo account](https://docs.contabo.com/docs/account-management/user-management/)
   with an `apiPermission` role granting only `GET` on `/v1/compute/instances` and
   `/v1/compute/instances/{instanceId}`. Obtain a temporary OAuth access token outside Ever One.
   Find `tenantId` and `customerId` on an instance you can already see through the
   [Contabo API](https://api.contabo.com/). Keep passwords and client secrets in your own
   credential store.
2. In **Infrastructure → Connected accounts**, choose **Contabo** and enter both IDs and the
   token without a `Bearer` prefix. For the CLI, replace both placeholders in
   `ever-one accounts connect contabo --field tenant_id=TENANT_ID --field customer_id=CUSTOMER_ID --token-stdin`
   and pipe the token in from a secret manager.
3. Open **Found** and choose **Adopt** on an instance you control. Follow the
   [enrollment instructions](#adopting-a-server) to join your fleet. To let an MCP agent
   review the inventory, grant `discovery:read` and use `discovery__items__list` with the
   source `account.contabo`. Keep the token out of agent conversations.

The connector reads instance lists and individual instance details, plus
[snapshot metadata](#snapshots-in-connected-accounts) when enabled. Every instance
must match both IDs. An empty account cannot prove its identity, so connecting requires at
least one visible instance. If a later scan returns zero instances, mismatched IDs or an
incomplete page, Ever One keeps the previous inventory. The provider continues billing for
your machines. When the token expires, disconnect and reconnect with a fresh token for the
same tenant and customer. Enrolled agents keep running.

### DigitalOcean

The `cloud-digitalocean` plugin is the account provider `digitalocean` (source
`account.digitalocean`) whenever the plugin is on.

- **Connect** with an API token (method `token`). **Read scope is enough**: One only lists and
  reads. A token with write scope also lets compute create servers in the same account.
- **Lists:** droplets (`cloud.server`), volumes, reserved IPs, firewalls, load balancers, managed
  databases, Kubernetes clusters and domains (`dns.zone`: the number of records and the name
  servers from the zone file, a record over several lines counted once; no record data). Object
  storage is not on this API and is not listed. [Snapshot discovery](#snapshots-in-connected-accounts)
  is optional. Configure the final API endpoint directly. The plugin refuses redirects.
- **Calls:** `GET` only, to `api.digitalocean.com`, 15 seconds each and never past the caller's
  deadline (a scan's call ends when the scan's time does), answers read up to 8 MiB;
  paging by page number (the next page's address in an answer is never followed); the provider's
  limit is 5,000 calls an hour, so a scan uses at most 2,500.
- **A malformed answer fails the kind**, which keeps its earlier items: an answer that is not an
  object or has no list of the kind (`null` is an empty list), or a next-page link without a
  usable page number. Snapshot pages require an array, a consistent total and consecutive
  pages. A null snapshot list fails the scan for that kind.
- A managed database's connection details, users and passwords are never read into an item.
- Setting `per_page` (1 to 200, default 100) is the page size of a listing; domains are listed
  ten a page at most, since each carries its whole zone file.

### Linode

The `cloud-linode` plugin discovers existing instances. It ships with the server's standard
features and is off by default. To enable it, set `"cloud-linode": { "enabled": true }` in the
server's plugin configuration. Check `ever-one accounts providers` for `linode` before connecting.

1. In **Infrastructure → Connected accounts**, choose **Linode**. Give the connection a name
   and enter a personal access token with `linodes:read_only`. You can also pipe a token from a
   secret manager into `ever-one accounts connect linode --field token=-`.
2. Open **Found** to review the instances your token can see. A scan reads instance metadata.
   The plugin has no create, power, snapshot or delete operations.
3. Choose **Adopt** on a machine you control to enroll it as your own server. Use the
   [enrollment instructions](#adopting-a-server) to connect its agent. If the machine has only
   private addresses, run the installation command on the machine. Do not paste credentials or
   installation instructions into an agent conversation.

The provider bills your account for these machines. Disconnecting the account leaves them running
and does not revoke a server's agent. The existing [adoption rules](#adopting-a-server) apply.

For an MCP agent, connect the account first and give the agent the connection ID.
`accounts:read` allows `accounts__list` and `accounts__get`. Grant `discovery:read` to review
`cloud.server` items with `discovery__items__list`. Starting a new scan with `accounts__scan`
requires `accounts:connect`, which also permits account changes. Keep this permission with an
operator if the agent only needs to review inventory.

The plugin calls only the [instance list](https://techdocs.akamai.com/linode-api/reference/get-linode-instances)
and [instance detail](https://techdocs.akamai.com/linode-api/reference/get-linode-instance) endpoints
at `api.linode.com`. It verifies the account using the provider's
[`X-Customer-UUID` response header](https://techdocs.akamai.com/linode-api/reference/response-headers).
A missing, repeated or malformed ID blocks connection. The plugin checks this header again on
every page and instance read. A new token for the same account preserves this identity without
requiring billing access. The discovery source is `account.linode`. If an identity changes,
a page is incomplete, a server repeats or a total changes, the scan leaves earlier items intact.

### OVHcloud Public Cloud

The `cloud-ovhcloud` plugin discovers existing instances in **one Public Cloud project per
connection**. It is off by default. To enable it, set `"cloud-ovhcloud": { "enabled": true }`
in the server's plugin configuration and check `ever-one accounts providers` for `ovhcloud`.
This connector supports Public Cloud instances and optional
[snapshot discovery](#snapshots-in-connected-accounts). VPS services use a separate API.

1. Use an [OVHcloud service account](https://docs.ovhcloud.com/en/guides/manage-and-operate/api/manage-service-account)
   scoped to the chosen project. Grant only the [project and instance read permissions](https://api.eu.ovhcloud.com/1.0/cloud.json),
   `publicCloudProject:apiovh:get` and `publicCloudProject:apiovh:instance/get`. Obtain a
   [temporary OAuth access token](https://docs.ovhcloud.com/en/guides/account-and-service-management/account-information/authenticate-api-with-service-account)
   outside Ever One. Keep the client secret in your own credential store.
2. In **Infrastructure → Connected accounts**, choose **OVHcloud Public Cloud**. Enter the
   account's API region (`eu`, `ca` or `us`), its 32-character lowercase project ID and the
   access token without a `Bearer` prefix. For the CLI, pipe the token from a secret manager
   into `ever-one accounts connect ovhcloud --field region=eu --field project=PROJECT_ID --token-stdin`,
   replacing the region and `PROJECT_ID` with your own values.
3. Open **Found** and choose **Adopt** on an instance you control. Follow the
   [enrollment instructions](#adopting-a-server) to join your fleet. Floating IPs and private
   addresses are excluded from automatic SSH host selection. Agents can review discovered
   machines with `discovery__items__list` and `discovery:read` without receiving a cloud token.

The plugin confirms that the selected project is active and matches the provider's response.
It reads that project's instances and, when enabled, its snapshot metadata. It excludes
rescue passwords and SSH keys from discovery. The source is `account.ovhcloud`.
Your provider continues to bill the machines. Ever One does not renew this token. When it
expires, disconnect the old connection and reconnect with a fresh token for the same region
and project. Previously enrolled servers keep their agents.

## Importers

An importer turns an account's `app.project` item, or a platform's project file, into the input of
the Git deploy flow, with **findings** (variables that need values, domains to move, the framework
detected again) and what has **no equivalent** in One. Importers are pure: they read what they are
given and fetch nothing, and a plan holds variable names, never values.

## The fake provider (tests and demos)

`account-fake` registers only with `{"account-fake": {"enabled": true}}` or `ONE_ACCOUNT_FAKE=1`.
It reads named fixtures (`small`: one object of every kind; `paged`: seven servers in pages of two;
`sentinel`; `churn-a` and `churn-b`): a credential names one in its `account` field, and a token or
key that starts with `revoked` is refused. Its importer `fake` reads the fake's projects and the file
`fake-platform.json`.

Tests script it per workspace and read its call log:

```http
POST /v1/account-fake/script
{ "workspace": "<id>", "rate_limited_calls": 1, "retry_after_seconds": 3,
  "revoked": false, "fixture": "churn-b", "fail": { "cloud.volume": "forbidden" }, "delay_ms": 0 }

GET /v1/account-fake/calls?workspace=<id>
```

## For plugin authors: the conformance kit

`ever-one-account-api` with the feature `testing` holds the suite every provider passes
(`testing::run`): the credential verifies; every kind is paged to its last page with each object
exactly once; a 429 with `Retry-After` comes back as a rate limit with that delay; a revoked
credential is refused; every request was a read. `testing::RecordingStandIn` is the in-process HTTP
double a real provider is tested against: it serves recorded answers and records each request's
method, path, query and body.
