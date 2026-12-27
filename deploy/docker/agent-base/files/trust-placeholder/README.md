# Trust anchors (placeholder)

A real build passes `-var trust_dir=<dir>` with `instance-ca.pem` (Ever One's Instance CA chain),
`enrollment-response.pub` and `egress-policy.pub` (the controller's Ed25519 public keys) and
`release-signing.pub` (Ever Ops' release-signing key). Only a build with `allow_pending_runtime = true`
may use this placeholder directory, and such an image is never selectable (spec 015 decisions 4 and 6).
