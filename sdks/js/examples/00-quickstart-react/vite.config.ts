import type { IncomingMessage, ServerResponse } from 'node:http';
import { fileURLToPath } from 'node:url';
import { defineConfig, searchForWorkspaceRoot } from 'vite';

// `@reactor-team/js-sdk` is linked in from the SDK's working tree (`../..`).
// Vite only serves files under the workspace root by default, so its `dist/`
// needs to be allowed explicitly, or loading it 403s.
const sdkRoot = fileURLToPath(new URL('../..', import.meta.url));

// The server half of the quickstart: exchange REACTOR_API_KEY for a
// short-lived token scoped to the model, so the key never reaches the browser.
// A real app does this in its own backend; here the Vite dev server does it.
async function mintToken(): Promise<string> {
  // docs:start mint-token
  const r = await fetch('https://api.reactor.inc/tokens', {
    method: 'POST',
    headers: {
      'Reactor-API-Key': process.env.REACTOR_API_KEY!,
      'Content-Type': 'application/json',
    },
    body: JSON.stringify({
      authorization_details: [
        { type: 'session', resources: { models: { match: ['reactor/fast-h3-omni'] } } },
      ],
    }),
  });
  const { jwt } = await r.json();
  // docs:end mint-token

  if (typeof jwt !== 'string') {
    throw new Error(`POST /tokens answered ${r.status} without a token`);
  }
  return jwt;
}

function tokenRoute(_req: IncomingMessage, res: ServerResponse): void {
  res.setHeader('content-type', 'application/json');
  res.setHeader('cache-control', 'no-store');
  if (!process.env.REACTOR_API_KEY) {
    res.statusCode = 500;
    res.end(JSON.stringify({ error: 'REACTOR_API_KEY is not set — see README.md' }));
    return;
  }
  mintToken().then(
    (jwt) => res.end(JSON.stringify({ jwt })),
    (error: unknown) => {
      console.error('[reactor-token]', error);
      res.statusCode = 502;
      res.end(JSON.stringify({ error: 'could not create a session token — see the dev server log' }));
    },
  );
}

export default defineConfig({
  // The SDK is linked from its working tree, which has its own copy of React
  // for its tests. One React per app: resolve it from this project only.
  resolve: { dedupe: ['react', 'react-dom'] },
  server: {
    fs: { allow: [searchForWorkspaceRoot(process.cwd()), sdkRoot] },
  },
  plugins: [
    {
      name: 'reactor-token',
      configureServer(server) {
        server.middlewares.use('/api/token', tokenRoute);
      },
    },
  ],
});
