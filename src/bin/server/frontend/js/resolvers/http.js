// The fetch the resolvers use: `fetchFn(url, {method, headers, body})` ->
// {status, headers, text()}. `headers` is a plain object with lower-case
// names, where `set-cookie` is an array. In the native shell this is the
// bridge's `fetch` command (no CORS, and it sets any header); in node (the
// tests) it wraps global fetch.

export async function json(fetchFn, url, opts = {}) {
  const res = await fetchFn(url, opts);
  const text = await res.text();
  let data = null;
  try {
    data = JSON.parse(text);
  } catch {
    // Leave null: the caller reports the status.
  }
  return { status: res.status, headers: res.headers, data };
}

/// `name=value` pairs of a response's Set-Cookie headers, as a Cookie header.
export function cookieHeader(headers) {
  const raw = headers["set-cookie"] || [];
  return (Array.isArray(raw) ? raw : [raw]).map((c) => c.split(";")[0]).join("; ");
}
