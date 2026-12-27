# ever-one-instance-fakes

Doubles of everything the agent runtime (`ever-instance-agent`, [spec 016](../../specs/016-agent-runtime-v0/spec.md))
talks to, so the runtime is proven without a cloud account, a controller or a model key (constitution I: a fake
beside every provider). **A test double, never a service.**

| Fake | Plays | What it does |
|---|---|---|
| `DevCa` | Ever One's Instance CA | One P-256 CA signs every fake's server certificate (`localhost`, `127.0.0.1`) and the instance client certificates issued from CSRs (CN `ins_<id>`, URI SAN `spiffe://one.ever.co/instance/<id>`). |
| `FakeController` | a controller's Runtime API (`instance-proto`) | Enrollment (single-use `etie_` tokens, `token_invalid` / `binding_mismatch` / `image_mismatch`, the response signed `Ever-Signature` = Ed25519 over the canonical JSON; good, bad or missing on demand), the link (`hello`/`welcome`, `uack` per durable `seq`, duplicates counted, unacked down frames redelivered after a reconnect, `ping`/`pong`), meter events (dedupe on `event_id` and (`boot_id`, `seq`), `acked`, rejections, `429` on demand), uploads, GitHub tokens, certificate renewal (rotate nonces), the `mcp/<server>` lease and release bundles (`/_bundles/<slug>@<version>.tar.zst`, signed over the hex sha256 with a separate release key). Signs `config.update` the same way as enrollment. |
| `FakeGateway` | Ever One's inference gateway | mTLS + `Authorization: Bearer etlp_…`; `/v1/messages`, `/v1/chat/completions`, `/v1/responses` replaying [`recordings/`](recordings) (streamed SSE or JSON, the request's model filled in) or queued responses, with `X-Ever-Cost-Micros`; `429 {"error":"budget_exhausted"}` on demand; every request recorded. |
| `FakeBao` | Ever One's bao-edge | Certificate login for `instance-<id>` (the certificate must name that instance), `kv-instances/data/<id>/<item>` (`llm`, `relay`, `volume`, `archive`), `renew-self`, `revoke-self`; revoked, expired or foreign tokens are `403`. |

`Fakes::start(FakesOptions::default())` starts all three on ephemeral loopback ports, wired together (the
controller's enrollment points at the gateway and bao-edge; the gateway accepts bao's `llm.token`). No fake uses a
timer, so tests may run under a paused tokio clock.

## The binary

```sh
ever-one-instance-fakes serve --state-dir /tmp/fakes [--admin 127.0.0.1:0]
```

Writes `fakes.json` (`controller_url`, `link_url`, `llm_url`, `bao_url`, `admin_url`, `ca_pem_path`,
`enroll_key_path`, `release_key_path`) and the CA and public keys, then serves a plain-HTTP **loopback-only** admin
API:

| Call | Effect |
|---|---|
| `POST /_admin/token {instance_id, machine_id?, image_version?}` | `{token}` — a single-use enrollment token |
| `POST /_admin/down` (a frame body `{type, payload}`) | `{id}` — queues a down frame |
| `POST /_admin/config-update` (a `ConfigUpdate`) | `{id}` — signs it and queues it |
| `POST /_admin/release {slug, version, files: {path: base64}}` | the `ReleasePin`; later enrollments carry it |
| `GET /_admin/frames`, `GET /_admin/meter`, `GET /_admin/uploads`, `GET /_admin/gateway-requests` | what the fakes received (the bearer redacted) |
| `POST /_admin/disconnect` | closes the live link |
