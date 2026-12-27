// Runs with `node --test`: Node strips the types of `model.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import { consentRequest, scopeList } from "./model.ts";

test("the consent request comes from the query string", () => {
  const r = consentRequest(
    "?client_id=mcp_1&redirect_uri=http%3A%2F%2F127.0.0.1%3A9%2Fcb&code_challenge=abc&state=s",
  );
  assert.equal(r?.client_id, "mcp_1");
  assert.equal(r?.redirect_uri, "http://127.0.0.1:9/cb");
  assert.equal(r?.state, "s");
  assert.equal(r?.scope, undefined);
  assert.equal(consentRequest("?client_id=x"), null);
});

test("scopes are permission tokens only", () => {
  assert.deepEqual(scopeList("projects:read openid teams:invite"), [
    "projects:read",
    "teams:invite",
  ]);
  assert.deepEqual(scopeList(undefined), []);
  // Never granted to an MCP client, so never shown as if it were.
  assert.deepEqual(scopeList("ever-auth:use projects:read"), ["projects:read"]);
});
