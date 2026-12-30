// The only workerd service listening on a socket. Only the local gateway
// receives this per-run key. Neither user code nor the asset service sees it.
const encode = new TextEncoder();
export default {
  async fetch(request, env) {
    const supplied = encode.encode(request.headers.get(env.FIELD) ?? "");
    const expected = encode.encode(env.KEY);
    if (!expected.length || supplied.length !== expected.length ||
        !crypto.subtle.timingSafeEqual(supplied, expected)) {
      return new Response(null, {status: 403});
    }
    const clean = new Request(request);
    clean.headers.delete(env.FIELD);
    for (const name of [...clean.headers.keys()]) {
      if (name === "forwarded" || name.startsWith("x-forwarded-")) clean.headers.delete(name);
    }
    return env.NEXT.fetch(clean);
  }
};
