// Private worker binding for this process. No network, app credential or filesystem.
import { echo } from "./echo.js";
export default {
  fetch(request, env) {
    const url = new URL(request.url);
    if (url.origin !== env.ISSUER || request.headers.has('authorization')) {
      return new Response(null, { status: 403 });
    }
    if (request.method === 'GET' && url.pathname === '/.well-known/ever-apps/jwks.json' && !url.search) {
      return Response.json(env.PUBLIC_KEYS, { headers: { 'Cache-Control': 'public, max-age=300' } });
    }
    if (env.CAPTURE && (url.pathname === "/v1/mail" || url.pathname === "/v1/events") && !url.search) {
      if (request.method !== "POST" || request.headers.has("x-ever-identity")) {
        return new Response(null, {status: 403});
      }
      if (!/^application\/json(?:\s*;|$)/i.test(request.headers.get("content-type") || "")) {
        return new Response(null, {status: 415});
      }
      // Never forward the original URL, headers, credentials or response location.
      const route = url.pathname === "/v1/mail" ? "/preview/mail" : "/preview/events";
      return env.CAPTURE.fetch("http://local-data" + route, {
        method: "POST", body: request.body, redirect: "manual"
      });
    }
    if (env.MODELS.length && url.pathname.startsWith("/v1/ai/") && !url.search) {
      return echo(request, url.pathname, env.MODELS);
    }
    return new Response(null, { status: 404 });
  }
};
