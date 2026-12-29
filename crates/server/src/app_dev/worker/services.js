// Private worker binding for this process. No network, app credential or filesystem.
export default {
  fetch(request, env) {
    const url = new URL(request.url);
    if (url.origin !== env.ISSUER || request.headers.has('authorization')) {
      return new Response(null, { status: 403 });
    }
    if (request.method === 'GET' && url.pathname === '/.well-known/ever-apps/jwks.json' && !url.search) {
      return Response.json(env.PUBLIC_KEYS, { headers: { 'Cache-Control': 'public, max-age=300' } });
    }
    return new Response(null, { status: 404 });
  }
};
