# Create and develop Apps

Spec 092 (H71) builds on the [App document and signed release](../089-app-document-release/spec.md), [gateway](../088-app-gateway/spec.md) and [approval record](../090-app-services/spec.md). [Tasks](tasks.md) track which parts have been exercised. See the [command guide](../../docs/app-releases.md) for available commands.

## User journeys

1. An engineer creates a folder and runs a working App without a repository host, AI account or network. A person starting in Apps chooses a template or brings a coding tool. A person with a published release uses the independent install path in spec 089.
2. An author adopts an existing project after reviewing a proposed document. One runs the checked output behind the local gateway. It reports unsupported services and stops on a change of access.
3. A team starts a workspace session from a template, repository, fork or a short idea. The author sees proposed permissions and cost limits before a hosted run starts. The run finishes at a private preview. An authorized person decides whether to request a release.
4. An operator selects a project and target on the first deployment. One confirms the actual exposure before writing. A repeat uses the checked link. A private release goes through the gateway and permission review.

## Acceptance

- A1. The CLI and workspace use the same embedded starter contents. A name is a single App slug. Reject an invalid name or damaged bundle before writing, never replace an existing project and run no package lifecycle scripts. Include the App document, README and short agent instructions. Offer a Git repository and first commit, with an explicit way to skip Git.
- A1a. A guided start asks no more than two questions. An empty name cancels. Scripts give the name explicitly or use an empty folder with `--here`. A named project defaults to a static site.
- A2. Keep the setup and build instructions available offline. The console and CLI agree on the build text. Never send the idea from a local command dialog. Neither prompt confers authority to buy capacity, sign a package or grant a permission.
- A2a. Local worker settings are editable only when the author declared a prompt. Keep values out of status output, command arguments, release packages and process environments. Refuse linked, tracked and shared files. Preserve comments and other inputs across changes.
- A3. Expose workspace actions only with Studio enabled. Allow team members to create template sessions. Authors see their own sessions. Managers can inspect the team's sessions. A guest receives no access by default. Keep prompts, credentials and code out of audit records.
- A4. Limit open sessions to 20 per person and 200 per workspace. A retry of the same request must not consume another slot. A session must not create resources, incur charges or start an agent as a side effect of reading a template.
- A4a. A template session can be opened locally only with a matching workspace, session, starter identity and file digest. Reject expired, canceled or altered selections before writing. Closing a selection never removes local files. A session does not store edits made after creation.
- A4b. Record the full requested access on a signed private placement only for the authenticated requester after a recent sign-in. A key, a stale page or a different release cannot record it. A read receipt cannot advance placement or grant access.
- A5. A hosted agent works with a scoped delegation, an explicit budget and a stop control. A fresh checkout runs checks outside the agent. Before publication compare the signed requests with the current release and record the person's decision. A wider permission needs approval even when the deploy command uses automatic confirmation.
- A6. Keep local authoring usable while the platform is unavailable. The console offers a command with the stream down and with an empty catalogue. Require keyboard access, readable contrast and a layout that fits 360 pixels.
- A6a. Inspect the App document before build inference. Preserve the access policy on private Apps, including when a repository contains a Dockerfile or Compose file or when the branch changes during deployment. A source plan cannot substitute for approval of a signed release.
- A7. An unlinked folder never chooses a project or target silently. Keep the normal server-side target and approval checks. Folder upload excludes local state and secrets. Confirm success through the observed release and resource generation.

See the [implementation plan](plan.md).
