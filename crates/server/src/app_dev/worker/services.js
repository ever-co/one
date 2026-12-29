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
    if (env.MODELS.length && url.pathname.startsWith("/v1/ai/") && !url.search) {
      return echo(request, url.pathname, env.MODELS);
    }
    return new Response(null, { status: 404 });
  }
};
