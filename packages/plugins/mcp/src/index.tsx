import { definePlugin } from "@ever-one/plugin-sdk";
import { lazy } from "solid-js";

/**
 * MCP: where a remote MCP client's OAuth sign-in asks the person for consent (spec 006 decision
 * 9). The server sends `/oauth/authorize` here once the client and its redirect are checked.
 */
export default definePlugin({
  id: "mcp",
  name: "MCP",
  routes: [{ path: "/oauth/consent", component: lazy(() => import("./pages/consent")) }],
});
