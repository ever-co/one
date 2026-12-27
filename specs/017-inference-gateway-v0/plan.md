# Plan 017

Spec: [spec.md](spec.md).

## Phases

The gateway v0 is one phase:

- contract: `InstanceIdentity`, the additive usage / statement fields, the 1.1.0 document;
- `http-api`: `instance_router()`; `server`: the instance listener (shared `serve_on`), boot marker;
- plugin: migration, config, `resolve`, `tokens` + sinks + rotation, `budget` + caps, `store` (usage, hourly feed,
  events), `statement`, the control routes (registration, activity, overrides, kills, usage, statements), the
  data plane (`proxy`: auth, kill, resolve, budget, forward with fallbacks, stream tap, charge);
- `instance-fakes::FakeProvider`, the fake gateway's cost comment, the relay's comment reader;
- `platform-fake` + conformance (new fields, the capture case split);
- e2e `e2e::inference` (A7-3 … A7-9) and the conformance skip list.

## Test strategy

- Unit tests in the plugin for `resolve`, `budget`, price math, the usage parser, cursors, the canonical JSON.
- The OpenBao sink against an axum double in the plugin's tests.
- `crates/server/src/e2e/inference.rs` on real Postgres: the server's platform and instance listeners (mTLS, dev CAs:
  the platform CA for callers, an `instance-fakes` `DevCa` as the Instance CA), `FakeProvider` for Anthropic and
  `OpenAI`, the spec 016 `Relay` in front, the `memory` token sink.
- The conformance suite against `platform-fake` (all pass) and the real service (the four named skips).
