// The only input is a verified in-memory map. Never resolve a file on the host.
export default {
  fetch(request, env) {
    const missing = () => new Response(null, { status: 404 });
    if (request.method !== 'GET' && request.method !== 'HEAD') return missing();
    const raw = new URL(request.url).pathname;
    if (/%2f|%5c/i.test(raw)) return missing();
    let path;
    try {
      path = decodeURIComponent(raw.slice(1));
    } catch {
      return missing();
    }
    if (path.startsWith('/') || path.includes('\\') || path.split('/').some(s => s === '.' || s === '..')) {
      return missing();
    }
    if (!path || path.endsWith('/')) path += 'index.html';
    const file = name => Object.hasOwn(env.FILES, name) ? env.FILES[name] : null;
    let item = file(path);
    let status = 200;
    if (!item && env.FALLBACK === 'index') item = file('index.html');
    if (!item && env.FALLBACK === '404') {
      status = 404;
      item = file('404.html');
    }
    if (!item) return missing();
    const [type, data] = item;
    const body = request.method === 'HEAD' ? null : Uint8Array.from(atob(data), c => c.charCodeAt(0));
    return new Response(body, { status, headers: { 'Content-Type': type } });
  }
};
