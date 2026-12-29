# Gateway policy service

Build One with `cargo build --locked --bin ever-one --features ever-one-server/plugin-app-gateway`.
The plugin is opt-in. It contributes the gateway tables, a publisher for signed policy
documents, the `app-gateway.publish` program and the control link under
`/v1/app-gateway/link/`. Use an origin without credentials or a path for
`ONE_PUBLIC_URL`. Each control request must prove possession of the installed
gateway's key. A browser session or One API key cannot substitute for that proof.

The service expects a provisioned gateway, a workspace policy key backed by the
configured secrets service and an authorized caller that owns the route. Starting
One does not provision any of these. Changes requiring an access approval stay
proposed. The automatic public static deployment flow cannot expose private apps
through this plugin.

Run `cargo test -p ever-one-plugin-app-gateway -p ever-one-app-gateway-link`
with `DATABASE_URL` set to a disposable PostgreSQL instance for the database
tests. With the feature enabled, `scripts/test-app-link-server.py` also checks
that the assembled HTTP server returns 401 on a policy request without a proof.
