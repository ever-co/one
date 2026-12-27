# Contributing

Thank you for helping with Ever One. [Running Ever One locally](docs/contributing.md) explains how to install the
tools, start the platform and preview the docs. This page holds the rules for a change.

1. **Work is spec-first.** `specs/` holds one folder per capability, and [its README](specs/README.md) lists them.
   A larger change starts with a specification the maintainers approve; a fix needs only a clear pull request.
   The project's principles are in [`.specify/memory/constitution.md`](.specify/memory/constitution.md).
2. **Base pull requests on `develop`.** Changes go from `develop` to `stage` to `main`.
3. **Everything is a plugin.** A new capability goes into `crates/plugins/` (and `packages/plugins/` where it has
   pages) behind a contract. `node tools/check-crate-tiers.mjs` checks which crate may depend on which.
4. **A change is done when it has its tests and its docs.** Run `just verify` before you push: it runs the lints,
   the Rust tests against PostgreSQL, the TypeScript checks and tests, and the web build.
5. **Do not edit a database migration that has been released.** Its checksum is recorded in every installation;
   add a new migration instead.
6. **Regenerate generated files with their tool**, and commit them with the change that caused them. For example,
   `UPDATE_GOLDEN=1 cargo test -p ever-one-k8s-render` renders `examples/apps/rendered/` again.
7. **Dependencies follow the licence policy** in `deny.toml`; `cargo deny` checks it.
8. **Give credit.** Do not add code you may not license this way. When you add files from another project, record
   the project and its licence text in [CREDITS.md](CREDITS.md).
9. **Report a security problem privately**, as [SECURITY.md](SECURITY.md) describes, never in a public issue or
   pull request.

[Spec 001, D19](specs/001-platform/plan.md) keeps the Rust crates unpublished and the frontend
packages restricted. In a new crate, inherit `publish.workspace = true` from the workspace, where
`publish` is false. Use the existing frontend packages as examples for the `prepack` hook and
file list. They ship the project notices alongside the source. Run
`node --test tools/package-policy.test.mjs` to check the manifests and the packaging hook.

See [TRADEMARKS.md](TRADEMARKS.md) for guidance on names and logos.

Please be kind and respectful in issues, reviews and discussions.
