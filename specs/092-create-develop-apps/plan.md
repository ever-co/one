# Creation plan

Keep template expansion, content identities and prompt text in `crates/starters`. This library has no network or filesystem authority. Its caller supplies a name, template and explicit access choice. It returns validated files or an error. The CLI alone owns local writes, Git, the gateway process and `.ever/` state.

Use the existing plugin action registry for `app-studio` and the plugin's own `p_app_studio` schema. Store the workspace, author, session kind, starter identity, state, limits and expiry. Enforce quotas under a workspace lock. Pin templates to the specific content selected by the author. A request to start a software agent is a separate action from a template selection. Permission to create templates must never imply permission to spend money.

Use the existing source, preview, approval and deployment owners. Store the grant review against the immutable package and access comparison. Neither a prompt nor a session is an approval. Delivery of a signed GitHub release stays independent of Studio and catalogue membership.

Test the shared package and router offline, then the live browser surface with a network-isolated test workspace. Run integration checks against disposable PostgreSQL databases, the existing target adapters and isolated node and Kubernetes workloads. Reserve production changes for operator approval.
