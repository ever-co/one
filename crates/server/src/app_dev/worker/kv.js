// An internal wrapped binding. The transport injects its credential outside JS.
const encoder = new TextEncoder();
function encode(options) {
  const bytes = encoder.encode(JSON.stringify(options));
  if (bytes.length > 6144) throw new RangeError("KV options are too large");
  return btoa(String.fromCharCode(...bytes)).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/, "");
}
function decode(value) {
  const bytes = Uint8Array.from(atob(value.replaceAll("-", "+").replaceAll("_", "/")), c => c.charCodeAt(0));
  return JSON.parse(new TextDecoder().decode(bytes));
}
function checkKey(key) {
  if (typeof key !== "string" || !key || key.includes("\0")) throw new TypeError("Expected a non-empty KV key");
  return key;
}
function options(value, names) {
  if (!value || typeof value !== "object" || Array.isArray(value) ||
      Object.keys(value).some(k => !names.includes(k))) throw new TypeError("Invalid KV options");
  return value;
}
export default function make({ GATE, NAME }) {
  async function send(operation, opts, body) {
    const response = await GATE.fetch("http://local/v1/" + NAME + "/" + operation, {
      method: "POST", headers: { "X-Ever-Options": encode(opts) }, body, redirect: "manual"
    });
    if (response.status === 404 && operation === "get") return null;
    if (!response.ok) {
      const problem = await response.json();
      throw Object.assign(new Error(problem.title), { status: response.status, limit: problem.limit });
    }
    return response;
  }
  async function getWithMetadata(key, opts = {}) {
    const { type = "text", cacheTtl } = typeof opts === "string" ? { type: opts } :
      options(opts, ["type", "cacheTtl"]);
    if (cacheTtl !== undefined && (!Number.isSafeInteger(cacheTtl) || cacheTtl < 5))
      throw new RangeError("cacheTtl must be at least five seconds");
    if (!["text", "json", "arrayBuffer", "stream"].includes(type)) throw new TypeError("Invalid KV type");
    const result = await send("get", { key: checkKey(key) });
    if (!result) return { value: null, version: null, expiration: null, metadata: null };
    const info = decode(result.headers.get("x-ever-meta"));
    const value = type === "stream" ? result.body : await result[type]();
    return { ...info, value };
  }
  async function get(key, opts) {
    return (await getWithMetadata(key, opts)).value;
  }
  return Object.freeze({
    get, getWithMetadata,
    async getMany(keys, opts) {
      if (!Array.isArray(keys) || keys.length > 100) throw new RangeError("Expected up to 100 keys");
      const result = new Map();
      for (const key of keys.map(checkKey)) result.set(key, await get(key, opts));
      return result;
    },
    async put(key, value, opts = {}) {
      if (typeof value !== "string" && !ArrayBuffer.isView(value) &&
          !(value instanceof ArrayBuffer) && !(value instanceof ReadableStream))
        throw new TypeError("Expected a string, bytes or stream");
      options(opts, ["expiration", "expirationTtl", "metadata", "ifVersion"]);
      for (const field of ["expiration", "expirationTtl", "ifVersion"]) {
        if (field in opts && (!Number.isSafeInteger(opts[field]) || opts[field] < 0))
          throw new TypeError("Expected a non-negative integer");
      }
      const result = await send("put", { ...opts, key: checkKey(key) }, value);
      return result.json();
    },
    async delete(key) { await send("delete", { key: checkKey(key) }); },
    async list(opts = {}) {
      const result = await send("list", options(opts, ["prefix", "limit", "cursor"]));
      return result.json();
    }
  });
}
