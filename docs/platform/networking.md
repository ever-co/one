---
title: "Networking on your servers"
description: "How a resource's routes reach the internet from your servers: route options, sign-in gates, maintenance and error pages, TCP and UDP on node ports, the firewall, and servers without public ingress."
sidebar_position: 4
---

Every server that runs resources runs an **edge**: a reverse proxy the node agent starts and
configures. It answers each route's [hosts](/platform/domains#routes-on-your-servers), obtains and
renews their certificates, and sends each request to a ready replica. This page covers what a
route can ask of the edge, and how traffic reaches a server that has no public address.

## Route options

A route in a resource's spec names a process and one of its ports; with no option it answers its
hosts on HTTPS (HTTP redirects to it) and passes requests through. Each option below is checked
when the release is made, so a mistake is refused by name instead of failing on the server.

| Option | What it does |
| --- | --- |
| `path`, `strip_prefix`, `add_prefix` | Answer a path prefix only; drop it, or add one, before the request reaches the process. |
| `protocol` | `http` (default), `h2c` (HTTP/2 without TLS to the process) or `grpc`. |
| `websocket`, `sse` | Keep upgraded and streaming connections open; compression stays off for `sse`. |
| `timeouts { read, write, idle }` | Seconds; the defaults are 60. |
| `compression` | On by default (off with `sse`). |
| `body_limit` | The largest request body, in bytes. |
| `headers { request_set, response_set, response_remove }` | Set request headers on the way in, set or remove response headers on the way out. |
| `redirects [{ from_path, to, status }]` | Answer a path with a redirect to a path or an `http(s)` URL (301, 302, 307, or 308 by default) instead of the process. |
| `ip_allow` | The client ranges let in (addresses or CIDRs); everyone else gets a 403. |
| `rate_limit { requests_per_minute, burst, key }` | Limit each caller: by address (`key: ip`, the default) or by a header (`key: header:<name>`). Refused on servers until the edge image with its rate-limit module is rolled out. |
| `error_pages { 502, 503, 504 }` | HTML (at most 64 KiB each) shown instead of the edge's or the process's own error page; the installation's default covers codes you leave out. |

## Sign-in gates

A route can require a sign-in before any request reaches the process (`auth`). Paths listed in
`public_paths` skip it (health checks, webhooks).

- **`basic { users_secret_ref }`**: HTTP basic credentials, as `htpasswd` bcrypt lines kept in a
  secret. The edge reads them when the release starts, never from the spec.
- **`platform { roles }`**: visitors sign in with their Ever One account, and only members of the
  resource's team (with one of `roles`, when given) get through. A visitor signs in once per host
  and gets a host-only cookie; the edge asks the agent, which asks Ever One, and keeps a positive
  answer for a minute.
- **`oidc { issuer, client_id, client_secret, allowed_emails, allowed_groups }`**: visitors sign in
  at your team's own identity provider; `allowed_emails` takes addresses or `@domain`s.

Behind `platform` and `oidc` the process gets the visitor's account in the header `X-Ever-Account`.
The edge sets it only after a sign-in: one that a visitor sends is dropped on every path, also on the
paths in `public_paths`, where the process gets none. The cookie of the gate never reaches the
process.

## Maintenance, error pages and host rules

- **Maintenance:** `domains.maintenance` puts a resource's routes (or one of them) in maintenance
  with a line for visitors. They get a 503 page with that line and `Retry-After` (paths in
  `public_paths` still reach the process). It takes effect within seconds, without a deploy; turning it off does the
  same.
- **Non-production hosts** (other environments and previews) answer with
  `X-Robots-Tag: noindex`, so they stay out of search results.
- **HSTS** is per domain (`domains.hsts`), off until you turn it on.
- **`www` and apex:** `domains.redirect` with `to-www` or `to-apex` makes one name answer only a
  permanent redirect to the other.

## TCP and UDP on node ports

A process port exposed `public` can also be reached on a **node port** of the server, for traffic
that is not HTTP: databases, brokers, game servers, DNS. A workload's `l4_routes` list them.

```yaml
l4_routes:
  - name: sql
    process: db
    port: pg               # the process port, exposed public; TCP or UDP as it is
    node_port: 15432       # optional: otherwise Ever One lends one from 10000-19999
    tls: passthrough       # none | terminate | passthrough (TCP only)
    ip_allow: [203.0.113.0/24]
    proxy_protocol: none   # none | v1 | v2 (TCP only)
    health: { interval_s: 10, timeout_s: 5, healthy: 2, unhealthy: 3 }
```

- **Ports are lent per server.** A route without a `node_port` gets the lowest free one of
  10000-19999 for its transport, and keeps it across releases while it asks for the same. A port
  is given back when its route goes or its workload is destroyed. A port another route holds is
  refused, unless both routes are TLS and ask for it: then they share it, and the edge tells them
  apart by the name in the TLS handshake (SNI).
- **TLS:** `terminate` ends TLS at the edge with the route's certificate (its generated host and
  bound domains), and the process gets plain TCP. `passthrough` hands the encrypted stream to the
  process, which holds its own certificate, and routes by SNI. `none` passes bytes as they are.
- **Only servers that can** take layer-4 routes: those whose agent runs the edge image with its
  layer-4 module (the agent reports it, and the placement sees it). Others refuse the route by
  name.

### The firewall

After the edge takes a new state, the agent lets in exactly the node ports its routes listen on
in the server's own firewall: `ufw` when the server has it, else `firewalld` while it runs. A
server with neither has nothing to open, and nothing is installed. The agent closes a port it
opened once no route holds it, and never touches a rule you made yourself, even for the same
port. Uninstalling the agent closes the ports it opened.

### Databases behind a node port

A passthrough route is always matched by SNI, so only clients that start TLS at once are routed
by it:

- **Postgres** clients with `sslnegotiation=direct` (libpq 17 and later) connect through a
  passthrough route with `sslmode=verify-full`. Older clients first send a plain request that names
  no host, and the edge closes the connection.
- **Engines whose server speaks first** (MySQL, MariaDB), and Postgres for older clients, need a
  route with `tls: none` on a node port of its own, with the database itself requiring TLS.
- **Engines that start with TLS** (Valkey, ClickHouse) pass through as they are.

## Servers without public ingress

A server behind NAT (a home lab, an office network) can still serve its routes: its traffic
comes through **Ever One's relay**. The server's agent keeps no port open to the internet. For
each visitor's connection, the relay asks the agent to dial back, and the agent connects that
stream to its own edge. TLS stays between the visitor and your server's edge: the relay holds no
certificate and reads nothing past the host name, and certificates are still obtained on your
server, through the relay.

- **Which servers:** one whose agent reports no public address uses the relay. A server target's
  `ingress` setting can say `relay` (always) or `direct` (never).
- **DNS:** the generated hosts of a relayed server point at the relay's name (a `CNAME`), and so
  do bound domains in a zone whose DNS provider is connected. A host that a server with public
  addresses also serves keeps those addresses.
- **Usage:** the bytes each way are counted per server and day, and the relay's meters can cap a
  team's use (a plan's allowance).
- **For now:** the relay carries HTTP and HTTPS routes; layer-4 routes on a relayed server are not
  reachable from outside yet.

### Self-hosting the relay

The relay is part of the `target-node` plugin and is off until you give it addresses:

| Setting | Variable | What it is |
| --- | --- | --- |
| `relay.http_listen` | `ONE_EDGE_RELAY_HTTP_LISTEN` | Where it takes plain HTTP (`0.0.0.0:80`). |
| `relay.https_listen` | `ONE_EDGE_RELAY_HTTPS_LISTEN` | Where it takes TLS (`0.0.0.0:443`); it is passed through, never ended. |
| `relay.name` | `ONE_EDGE_RELAY_NAME` | The relay's public name, which relayed hosts point at. |

With port 0 the system picks the port. The log line `relay: listening` gives the address each
listener is bound to.

Put both listeners behind a TCP (not HTTP) load balancer at the relay's name. A server dials back
to `/rt/edge/tunnel/` on Ever One's own URL. That path must reach the same process as the
listeners: run one relay replica, or route it with the same affinity as `/rt/console/`.
