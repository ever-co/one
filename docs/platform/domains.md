---
title: "Domains"
description: "Add a domain you already own, prove ownership via DNS, and attach it to projects."
sidebar_position: 4
---

The **Domains** page in Ever One™ is your team's org-level pool of custom domains. You add a domain your team *already owns*, prove ownership by publishing a DNS record, and then attach the verified domain to one or more [projects](/platform/projects).

:::note[Add-existing only]

Ever One never registers, purchases, or transfers domains — there is no registrar anywhere in the product. You bring a name you already control.

:::

## The flow

1. **Add** — on **Domains** (workspace-wide), enter a fully-qualified name you own (e.g. `careers.acme.com`), or a wildcard of one (`*.m.acme.com`, for one host per customer or tenant). Public-suffix apexes (`co.uk`, `github.io`, `*.co.uk`) are rejected; names are normalized lowercase and are unique per workspace.
2. **Publish the record** — the page shows the exact DNS record to add at your DNS provider: a `TXT` at `_ever-challenge.<your-domain>` with a `ever-verify=<token>` value (or a CNAME variant). A wildcard is proved at its apex: `*.m.acme.com` needs `_ever-challenge.m.acme.com`. Unless you connect your DNS provider (below), Ever One only ever *reads* DNS to check it — it never writes to your DNS provider.
3. **Verify** — hit **Verify**. The check is honest and point-in-time: *Verified* is recorded only when the record is actually found; "not found yet" (propagation pending) and "DNS lookup temporarily unavailable" are reported distinctly and never count as success. Verify is idempotent — poll it as often as you like.
4. **Attach** — from a project's **Domains** tab, attach any *verified* pool domain (a wildcard is bound to a route instead, below). Attaching records the fact in your own Git registry (`projects/<slug>.yml` → `renderDeploy.domains[]`) as a reviewable commit. Unverified domains cannot be attached.
5. **Detach / remove** — detaching un-mirrors the name from that project (the domain stays pooled); removing deletes the pool entry and un-mirrors it from every attached project.

:::note[Attach records facts — it does not route traffic]

Wiring the verified name into serving (edge/ingress) is a deployment concern layered separately; this surface manages ownership and the registry facts only.

:::

## Routes on your servers

A resource that runs on one of your servers answers its routes through the server's edge, a
reverse proxy the node agent runs and configures (it obtains certificates by itself, HTTP-01 or
TLS-ALPN-01).

- **Generated host.** Every resource gets a host before you add any domain:
  `one-<resource>-<project>.ever.app` in production, `one-<resource>-<environment>-<project>.ever.app`
  in other environments (a self-hosted installation sets its own zones in the `domains` plugin's
  settings: `prod_zone`, `nonprod_zone`, and then needs no prefix). `ever.app` is shared with Ever
  Works' managed Apps, which never take the label `one` or one starting `one-`, so every host One
  generates there starts with `one-` (setting `host_prefix`; the plugin refuses another prefix on
  `ever.app`). Ever One's own dev and stage share the zone with production and use `one-dev-` /
  `one-stage-`, so a project may not be called `www`, `dev` or `stage`, or start with `dev-` or
  `stage-`. `ever.app` is not on the Public Suffix List, so browsers treat every site under it as
  one site for cookies. Names longer than a DNS label are shortened with a short
  hash; when a name is taken the team's 4-character suffix is added. A resource keeps its name.
- **Bind a verified domain** to a route: `domains.bind` with the domain, the resource, its
  environment and the route's name (`POST /v1/actions/domains.bind`). Only a verified domain is
  bound, and a host and path answer one route in the whole installation; the refusal (`409`, its
  detail starting `host-bound:`) does not say who holds it. The same bind sent again by the team
  (same resource, environment, route and path) answers the binding it made and changes nothing.
  `domains.unbind` (by the binding's id) takes it off; `domains.bindings` lists them.
- **Wildcards.** A verified wildcard such as `*.m.acme.com` is bound with `domains.bind` (a
  resource's spec names plain hosts only). It binds as itself (the route answers
  every host one label below it, e.g. a host per tenant) or lets any single host one label below
  it bind (`t1.m.acme.com`) without adding that host as a domain of its own. A bound wildcard is
  served only with a certificate Ever One holds for it, since a server cannot obtain a wildcard
  certificate by itself. Two ways to get one: connect the zone's DNS provider (below), and Ever
  One orders it from the installation's ACME issuer by DNS-01, writing and then removing the
  `_acme-challenge` record itself, usually within a few minutes, and renews it after two-thirds
  of its lifetime (a failed attempt is retried after 10 minutes); or upload one (below), which
  wins over the issued one. Until then `domains.routes` lists it as not served, with why. A host
  bound below a wildcard is served with its own certificate when it has one, else the wildcard's.
  With the zone connected, automatic DNS also writes the wildcard's own `A`/`AAAA` record.
- **Only what is verified and bound is served.** A route answers its generated host and the
  domains bound to it. A host the resource's spec names that is not bound (or not verified) is not
  configured; `domains.routes` (`POST /v1/actions/domains.routes { "resource" }`) shows each route
  with its generated host, its bound domains and the hosts it does not serve, with why.
- **A binding takes effect at once.** Binding or unbinding a domain, or a bound domain becoming
  verified or no longer verified, sends the servers running the resource its routes again with
  the new hosts, usually within seconds. Nothing is rolled out and nothing restarts; DNS records
  follow.
- **Certificates are kept.** The edge obtains each host's certificate itself and hands it to
  Ever One, which keeps it (the key encrypted with the installation's keys). A server that is
  replaced or reinstalled, or another server running the same resource, serves that certificate
  again at once instead of ordering a new one; a renewal on one server reaches the others within
  a minute. A server only ever gets the certificates of hosts a resource running on it answers.
  A certificate for a host nothing answers any more is kept for 30 days (in case it comes back),
  then dropped; an expired one goes a week after it expired.
- **Your own certificate.** `domains.certificate-upload` with a verified domain (a verified
  wildcard, or a host one label below one, too), the certificate's
  chain and its private key (PEM; PKCS#8 or EC) keeps it with the key encrypted. The chain must
  name the domain and not have expired, and the key must be the certificate's. Every server
  answering the domain then serves it instead of ordering one, at once; the generated host stays
  on its own certificate. Warnings (`certificate.expiring`, also a webhook) go out 30, 14 and 7
  days before it ends and when it ends, after which the servers order their own again.
  `domains.certificate-remove` takes it off; `domains.certificates` lists the team's certificates
  (never a key).
- **Where the name points.** Each verification also looks up the name's `A` and `AAAA` records
  and says what it found (`pointing` on the domain): the servers serving it (`served`), a proxy
  in front (`proxied`, naming it), other addresses (`elsewhere`, with the servers' own), or no
  address at all (`none`). It never changes whether the domain is verified: that is the `TXT`
  record's alone. Cloudflare's published ranges are known out of the box; a self-hosted install
  adds other proxies with the `domains` plugin's `proxies` setting (`[{ name, ranges[] }]`).
- **Behind a proxy that ends TLS.** A server cannot obtain a certificate for a name whose traffic
  a proxy terminates, so a proxied domain comes with an offer: `domains.set-tls` with
  `mode: upstream-terminated` serves its hosts over plain HTTP on port 80 to the proxy's ranges
  only, trusting `X-Forwarded-*` from them alone (or name the ranges with `trusted`). A wildcard
  in this mode needs no certificate of its own. `mode: acme` turns it back.
- What else a route can ask of a server's edge (options, sign-in gates, maintenance, TCP and UDP
  ports, servers without public ingress) is on [Networking on your servers](/platform/networking).

## Automatic DNS (opt-in)

Connect a DNS provider for one zone and Ever One writes the records it needs there itself, so a
domain in that zone verifies and answers without copying records by hand:

- each domain's verification record;
- an `A` record for each public IPv4 address, and an `AAAA` record for each public IPv6 address,
  of every server that serves one of your hosts in the zone. A server with only IPv6 addresses
  gets `AAAA` records only. A host served only by servers without public ingress gets a `CNAME`
  to the relay instead ([Networking](/platform/networking#servers-without-public-ingress)). When a
  resource moves, loses the route or is removed, its records follow.

- **Connect** with `domains.dns-connect` (`provider`, `zone`, `token`) or
  `POST /v1/domains/dns-providers`. Give it a token that can edit that one zone's DNS and nothing
  more. Providers:

  | `provider` | Token |
  |---|---|
  | `cloudflare` | An API token with *Zone → DNS → Edit* for the zone. Records Ever One writes are never proxied. |
  | `digitalocean` | A personal access token with the `domain` read and write scopes. |
  | `hetzner` | A Hetzner Console (Cloud) project API token with read and write access; the zone is in that project. |
  | `route53` | An access key as JSON, `{"access_key_id": "…", "secret_access_key": "…"}`, of an identity that may change the public hosted zone's records (`route53:ListHostedZonesByName`, `route53:ListResourceRecordSets`, `route53:ChangeResourceRecordSets`). |
 The provider checks the token first; Ever One keeps it encrypted with the installation's
  keys and never shows it again. `domains.dns-providers` lists your connected zones and whether
  each is syncing.
- **Only its own records.** Every record Ever One writes has a `TXT` record beside it,
  `_ever-<16 hex>.<name>` holding `ever-managed=<id>`, which marks it as Ever One's. It never
  changes or removes a record it did not write; where a provider keeps a name's records of one
  type together (Hetzner, Route 53), it adds and removes only its own value and leaves the rest
  of the set, TTL included, as it was. A record you or another tool
  made that stands in the way (another address for the name, or a `CNAME`) is never replaced
  silently: the record waits in `conflict` and `domains.dns-records` shows what is in the way.
  `domains.dns-replace` confirms the replacement, and the confirmation is in the audit log. `TXT`
  records sit side by side with yours.
- **Kept in step.** Adding or removing a domain syncs the zone; `domains.dns-sync` syncs it now. An
  hourly pass rewrites a managed record someone deleted and removes managed records nothing needs.
  `domains.dns-disconnect` removes every record Ever One wrote in the zone, then forgets the
  connection.

### The installation's own zones (self-hosting)

Generated hosts live in the installation's zones (`prod_zone`, `nonprod_zone`). A self-hosted
installation with a wildcard record pointing at one server needs nothing more. To have Ever One
write each generated host's `A` and `AAAA` records instead (several servers, IPv6-only servers),
name the zones in the `domains` plugin's settings:

```json
{ "installation_dns": [
  { "provider": "fake", "zone": "apps.example.com", "token_env": "APPS_DNS_TOKEN" }
] }
```

`provider` is one of the installation's DNS providers (`fake` is the test double). `token_env`
names the environment variable holding a token that may edit that zone; the token is
read from it at each sync and never stored. The same rules hold as for a connected zone: only
records tagged `ever-managed` are written or removed, and a record of yours in the way waits in
`conflict` (remove it yourself to let the generated host's record in). These zones are not shown
to any team. Removing a zone from the settings leaves the records written so far in place; naming
the zone again takes them back.

When one of these zones holds a generated zone (`prod_zone` or `nonprod_zone`, the zone itself or
a name below it), Ever One also obtains the installation's wildcard certificate for it
(`*.<generated zone>`) by DNS-01 through that zone, from the installation's ACME directory, and
renews it 30 days before it ends. Servers the installation itself runs for teams (platform
servers) serve the generated hosts with it, so a first deploy there never waits on a
certificate. A team's own server never receives its key: it obtains a certificate per host, as
before.

## From the command line

With Ever One's CLI, every step is an [action](/api):

```bash
ever-one call domains.list                                                               # the team's domains
ever-one call domains.add '{"name":"careers.acme.com"}'                                  # answers the DNS record to publish
ever-one call domains.verify '{"name":"careers.acme.com"}'                               # check the record now
ever-one call domains.attach '{"name":"careers.acme.com","projects":["acme-careers"]}'   # once it is verified
ever-one call domains.detach '{"name":"careers.acme.com","projects":["acme-careers"]}'
ever-one call domains.remove '{"name":"careers.acme.com"}'                               # detached from every project first
```

### In an Ever Zero repo, with the `0` CLI

In a data repo [linked](/platform/projects) to an Ever One project, the Ever Zero CLI, `0` ([which is which](/#two-command-lines)), works on the same pool:

```bash
0 domains ls              # list the domain pool
0 domains add <domain>    # add a domain you own
0 domains rm <domain>     # remove a domain from the pool
```

The verified-name facts live in your team's own Git registry: attaching a domain writes `renderDeploy.domains[]` in the project's `projects/<slug>.yml`. Cancelling the hosted platform leaves every `domains[]` fact in your registry intact and usable — the dashboard is a convenience, never a requirement.
