// A deterministic development fixture. No driver, network, credential or tool execution.
const classes = ["chat", "fast", "reasoning"];
const encoder = new TextEncoder();
const maxBytes = 65536;

async function read(request) {
  if (!request.body) return null;
  let length = 0;
  let text = "";
  const decoder = new TextDecoder("utf-8", { fatal: true });
  for await (const chunk of request.body) {
    length += chunk.byteLength;
    if (length > maxBytes) return null;
    text += decoder.decode(chunk, { stream: true });
  }
  return JSON.parse(text + decoder.decode());
}

function toolCall(input, text) {
  if (!/(^|\s)#tool(?:\s|$)/.test(text)) return null;
  const tool = input.tools?.[0];
  const name = tool?.function?.name;
  if (tool?.type !== "function" || typeof name !== "string" || !/^[a-zA-Z0-9_-]{1,64}$/.test(name)) {
    return null;
  }
  return { id: "call_echo", type: "function", function: { name, arguments: "{}" } };
}

function stream(base, content, call, headers) {
  const part = (delta, finish_reason = null) => ({
    ...base, object: "chat.completion.chunk", choices: [{ index: 0, delta, finish_reason }]
  });
  const chunks = [
    part({ role: "assistant" }),
    part(call ? { tool_calls: [{ index: 0, ...call }] } : { content }),
    part({}, call ? "tool_calls" : "stop")
  ];
  const body = new ReadableStream({
    pull(controller) {
      const chunk = chunks.shift();
      if (chunk) {
        controller.enqueue(encoder.encode("data: " + JSON.stringify(chunk) + "\n\n"));
      } else {
        controller.enqueue(encoder.encode("data: [DONE]\n\n"));
        controller.close();
      }
    }
  });
  return new Response(body, { headers: { ...headers, "Content-Type": "text/event-stream" } });
}

export async function echo(request, path, declared) {
  const requestId = "req_" + crypto.randomUUID();
  const headers = { "X-Ever-Request-Id": requestId, "Cache-Control": "no-store" };
  const error = (status, code, message) => Response.json({
    error: { code, message, requestId, help: "Check spec.ai.classes and the local worker guide." }
  }, { status, headers });
  const allowed = classes.filter(name => declared.includes(name));
  if (request.method === "GET" && path === "/v1/ai/models") {
    return Response.json({ object: "list", data: allowed.map(id => ({ id, object: "model", owned_by: "echo" })) }, { headers });
  }
  if (request.method !== "POST" || path !== "/v1/ai/chat/completions") {
    return error(404, "not_configured", "Only the local chat completion fixture is available.");
  }
  const input = await read(request).catch(() => null);
  if (!input || !Array.isArray(input.messages) || typeof input.model !== "string") {
    return error(400, "invalid_request", "Expected a model and messages within 64 KiB.");
  }
  if (!allowed.includes(input.model)) return error(403, "not_granted", "Model class not declared.");
  const last = input.messages.at(-1);
  if (last?.role !== "user" || typeof last.content !== "string" ||
      (input.stream !== undefined && typeof input.stream !== "boolean")) {
    return error(400, "invalid_request", "Expected a final user text message and optional stream flag.");
  }
  const content = "Echo: " + last.content;
  const call = toolCall(input, last.content);
  const base = { id: "chatcmpl-" + requestId, created: Math.floor(Date.now()/1000), model: input.model };
  if (input.stream) return stream(base, content, call, headers);
  const message = call ? { role: "assistant", content: null, tool_calls: [call] } : { role: "assistant", content };
  return Response.json({
    ...base, object: "chat.completion",
    choices: [{ index: 0, message, finish_reason: call ? "tool_calls" : "stop" }],
    usage: { prompt_tokens: 0, completion_tokens: 0, total_tokens: 0 }
  }, { headers });
}
