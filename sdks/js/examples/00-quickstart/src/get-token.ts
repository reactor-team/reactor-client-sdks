// The browser half of the token exchange: ask this app's own server (here,
// the route in vite.config.ts) for a token minted from REACTOR_API_KEY.
export async function getToken(): Promise<string> {
  const r = await fetch('/api/token', { method: 'POST', cache: 'no-store' });
  const body = (await r.json()) as { jwt?: string; error?: string };

  if (!r.ok || body.jwt === undefined) {
    throw new Error(body.error ?? `token request failed: ${r.status}`);
  }
  return body.jwt;
}
