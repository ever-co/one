# App release verification

A host resolves the repository and trusted publisher from its own policy and obtains the exact attachment from storage. Call `Source::parse` with that repository, then `verify` with the source, expected tag, attachment bytes and trusted public PEM. The verifier has no network or filesystem access. It returns an `Authenticated` only after the signature, version, commit, image reference, document and every S6 part pass validation.

For a deployment approval bind all four values below. Use the exact original manifest and blobs for provider calls.

| Value | Meaning |
| --- | --- |
| `envelope_digest()` | Entire signed attachment as stored |
| `publisher_digest()` | DER public key, independent of PEM line endings |
| `details().digest` | Immutable S6 manifest |
| `document_digest()` | Original App document |

Treat the short key ID as display text. A deployment also needs the correct workspace, destination, policy, permissions and a current target report. Recheck the retained release independently. Never accept a key from the same untrusted attachment or use digest strings submitted by a client as evidence.

A local runtime can consume `into_details()` to release the raw package buffers. A target that needs those buffers keeps the verified object and borrows `manifest()` and `blobs()`. Run `cargo test --locked -p ever-one-app-release` for the verifier and the [CLI tests](../../docs/app-releases.md#verify-the-cli) for the complete transport.
