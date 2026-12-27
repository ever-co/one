#!/usr/bin/env node
// ever-cc-bridge — the `claude-code` adapter's `sdk` driver (instance-agent spec §6.4; spec 016
// decision 22). It takes the Claude Code CLI's arguments and stdin protocol (`stream-json` user
// lines), runs the Claude Agent SDK's `query()` with streaming input, and prints every SDK message
// as one JSON line — the same events the CLI driver prints, so the adapter above is shared.
//
// Hooks are the SDK's (`PreToolUse`, `PostToolUse`, `Stop`, `SessionStart`, `PreCompact`), each
// asking the supervisor over `hook.sock` (`EVER_HOOK_SOCKET`): `canUseTool` alone would run only
// after the permission mode and allow rules. No secret passes through here; the model calls go to
// the local relay (`ANTHROPIC_BASE_URL`, `ever-local`).

import { readFileSync } from "node:fs";
import { createConnection } from "node:net";
import { createInterface } from "node:readline";
import { query } from "@anthropic-ai/claude-agent-sdk";

function parseArgs(argv) {
  const out = { addDirs: [] };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    const next = () => argv[++i];
    switch (a) {
      case "--model":
        out.model = next();
        break;
      case "--fallback-model":
        out.fallbackModel = next();
        break;
      case "--permission-mode":
        out.permissionMode = next();
        break;
      case "--max-turns":
        out.maxTurns = Number(next());
        break;
      case "--mcp-config":
        out.mcpConfig = next();
        break;
      case "--strict-mcp-config":
        out.strictMcpConfig = true;
        break;
      case "--append-system-prompt-file":
        out.appendFile = next();
        break;
      case "--settings":
        out.settings = next();
        break;
      case "--add-dir":
        out.addDirs.push(next());
        break;
      case "--resume":
        out.resume = next();
        break;
      default:
        break; // `-p`, the format flags and `--verbose` are the CLI's; the bridge is always both.
    }
  }
  return out;
}

const args = parseArgs(process.argv.slice(2));
const runId = process.env.EVER_RUN_ID ?? "";
const hookSocket = process.env.EVER_HOOK_SOCKET ?? "/run/ever-instance-agent/hook.sock";

// No answer within `ms` is an error, so a PreToolUse ask denies (fail closed) instead of waiting for
// the SDK's own hook timeout.
function ask(request, ms = 20000) {
  return new Promise((resolve) => {
    const socket = createConnection(hookSocket);
    let data = "";
    const timer = setTimeout(() => {
      socket.destroy();
      resolve({ error: "the instance supervisor did not answer in time" });
    }, ms);
    const done = (value) => {
      clearTimeout(timer);
      resolve(value);
    };
    socket.on("connect", () => socket.write(`${JSON.stringify(request)}\n`));
    socket.on("data", (chunk) => {
      data += chunk;
    });
    socket.on("end", () => {
      try {
        done(JSON.parse(data.split("\n")[0]));
      } catch {
        done({ error: "unreadable answer" });
      }
    });
    socket.on("error", (e) => done({ error: String(e) }));
  });
}

async function preToolUse(input) {
  const answer = await ask({
    op: "pre_tool",
    run_id: runId,
    tool: input.tool_name,
    input: input.tool_input ?? {},
  });
  const decision = answer?.ok?.decision === "allow" ? "allow" : "deny";
  const reason = answer?.ok?.reason ?? answer?.error ?? "refused by policy";
  // Fail closed: no supervisor, no tool.
  return {
    hookSpecificOutput: {
      hookEventName: "PreToolUse",
      permissionDecision: decision,
      ...(decision === "deny" ? { permissionDecisionReason: reason } : {}),
    },
  };
}

function activity(event) {
  return async () => {
    await ask({ op: "hook", run_id: runId, event }, 5000);
    return {};
  };
}

const mcpServers = args.mcpConfig
  ? (JSON.parse(readFileSync(args.mcpConfig, "utf8")).mcpServers ?? {})
  : {};
const append = args.appendFile ? readFileSync(args.appendFile, "utf8") : undefined;

// stdin: one `{"type":"user","message":{…}}` line per message, as the CLI takes them.
async function* prompts() {
  const lines = createInterface({ input: process.stdin, crlfDelay: Infinity });
  for await (const line of lines) {
    if (!line.trim()) continue;
    let msg;
    try {
      msg = JSON.parse(line);
    } catch {
      continue;
    }
    if (msg.type !== "user") continue;
    yield { type: "user", message: msg.message, parent_tool_use_id: null };
  }
}

const options = {
  model: args.model,
  fallbackModel: args.fallbackModel,
  permissionMode: args.permissionMode ?? "acceptEdits",
  maxTurns: args.maxTurns,
  mcpServers,
  strictMcpConfig: Boolean(args.strictMcpConfig),
  additionalDirectories: args.addDirs,
  resume: args.resume,
  cwd: process.cwd(),
  env: process.env,
  settingSources: [],
  ...(args.settings ? { settings: args.settings } : {}),
  systemPrompt: { type: "preset", preset: "claude_code", ...(append ? { append } : {}) },
  hooks: {
    PreToolUse: [{ hooks: [preToolUse], timeout: 30 }],
    PostToolUse: [{ hooks: [activity("PostToolUse")] }],
    Stop: [{ hooks: [activity("Stop")] }],
    SessionStart: [{ hooks: [activity("SessionStart")] }],
    PreCompact: [{ hooks: [activity("PreCompact")] }],
  },
};

try {
  for await (const message of query({ prompt: prompts(), options })) {
    process.stdout.write(`${JSON.stringify(message)}\n`);
  }
} catch (error) {
  process.stderr.write(`ever-cc-bridge: ${error?.message ?? error}\n`);
  process.exitCode = 1;
}
