# Spec 008: Console v2 primitives

**Parent:** [spec 001](../001-platform/spec.md) and [rules.md](../001-platform/rules.md) R65 and R66.

**Framework side:** Zero 027 (`apps/cli/src/console/contracts-v2.ts` in `ever-co/zero`).

## 1. What this is

The `0` agent console already carries the v2 primitives in its own byte stream:
- `/plan`, the propose-only mode;
- `/agents`, specialist sub-agents under `.ever/agents/`;
- hooks;
- `--profile` overlays;
- `/mcp__<server>__<prompt>`;
- `/rewind` checkpoints;
- the teaching verbs `0 init`, `0 memory` and `0 validate`.

Ever One's console (spec 003, R60–R68) streams that console byte for byte. This spec adds what the hosted context owns, and nothing that re-implements the framework:

1. **A typed, governed control channel on the console relay.**
   - **Structured messages travel on the same socket as the terminal**, under the same authorization:
     - from runner to browser: a plan proposal with its preview link, a worker's status, a hook decision (display only), the active profile, the MCP prompt list, a checkpoint handle, a validate report, and a content-free op notice;
     - from browser to runner: typed ops.
   - **Content is refused at the boundary.** Every message is a strict, typed shape (unknown fields refused), and a deep key scan refuses any payload that carries a denylisted content key (`body`, `content`, `html`, `facts`, `everYml`, `overlay`, `secret`, `secrets`, `rendered`, `output`, `agentDef`, `journal`, `diff`, `fileContents`).
   - **Each kind has a declared direction.** A `hook` decision sent from the browser is rejected: the decision is computed by `0`, inside the job.
2. **Typed job ops.** `teach` (`init`, `memory`, `validate`), `plan`, `worker`, `checkpoint`, `rewind`, `profile`, `promote` and `rollback`.
   - Each op carries a content-free idempotency key, so a redelivered op takes effect once: `v2op:<session>:<kind>:<opId>` with the browser's own op id, else `v2op:<session>:<tag>`. The key counts only once a connected runner took the op; a refused op is answered with why (never with what it said).
   - Only writable viewers may send ops (as with input and save).
3. **Teaching verbs on the runner.** `init` scaffolds `.ever/instructions.md` and `.ever/journal/` in the checkout. `memory` appends an edit to `.ever/instructions.md`. `validate` checks the data repo read-only and answers with a report.
   - The edits are data in the person's own repository. The session's push-back (and "save", R64) carries them.
   - The other ops are answered with a notice. The page types `/plan <intent>` and `/rewind <id>` into `0` for the person, who submits them with Enter, so the framework runs them exactly as locally. A profile applies when a console starts (`0 --profile <name> …`).
   - The teaching verbs touch `.ever/` only, never through a symbolic link; `ever.yml` is read only when it is a plain file of at most 1 MiB.
4. **`SessionPrimitiveState`** (R66).
   - **Kept:** the session's active profile *name*, its checkpoint handles (Git refs in the person's repository) and its background worker ids. Nothing else is kept.
   - **Where:** in `p_console.session_state`: the profile when a session is created with one, the rest from the governed messages the relay forwards.
   - **Use:** a re-attaching browser reads it to resume.
5. **The palette and affordances.** The console page has:
   - a command palette, grouped by Teach, Direct, Inspect and Operate, plus the session's MCP prompts. The set is vendored from Zero's `contracts-v2.ts` by `scripts/sync-console-commands.mjs`, like the view kit;
   - a plan banner, whose preview is a link and never an iframe;
   - a workers tray, a profile chip, checkpoints with rewind, and the validate report.

   Choosing a slash command types it into the terminal.

## 2. Decisions

1. **Plan and rewind are the person's own keystrokes.** Zero exposes no op mode. The page types the slash command into `0` without submitting it; the person presses Enter, and the framework acts under its own permission mode and hooks. An op for them is answered with a notice.
2. **Data residency stays enforced in code.** The relay forwards a control message only after the strict parse and the key scan. A message that fails either is dropped and logged by kind only.
3. **One authority.** Ops need the same `console:write` that input needs. Control messages reach only the sockets already authorized for the session.

## 3. Acceptance

- The platform shows a plan, worker, checkpoint, hook or MCP control message as soon as the running `0` sends one. A `0` that
  sends none still gets the teaching verbs, the profile and the palette.
- There are tests for:
  - the envelope (strictness, the denylist, direction);
  - op idempotency;
  - the relay dropping a leaky message and an inbound `hook`;
  - the runner's teaching verbs;
  - the session-state allowlist;
  - the palette model.
- The console page passes the page-level axe check.
