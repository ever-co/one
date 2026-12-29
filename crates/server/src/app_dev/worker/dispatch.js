// This service has no external route. It is the only front of the local asset and worker bindings.
export default {
  async fetch(request, env) {
    const path = new URL(request.url).pathname;
    const matches = pattern => pattern.endsWith('/*') ? path.startsWith(pattern.slice(0, -1)) : path === pattern;
    if ((request.method === 'GET' || request.method === 'HEAD') && !env.FIRST.some(matches)) {
      const result = await env.ASSETS.fetch(request.clone());
      if (result.status !== 404 || env.FALLBACK !== 'none') return result;
    }
    return env.APP.fetch(request);
  }
};
