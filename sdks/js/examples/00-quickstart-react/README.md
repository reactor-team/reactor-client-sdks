# 00 — Quickstart (React)

The component the [docs quickstart](https://docs.reactor.inc/quickstart) shows
for React, kept here so CI type-checks it against the SDK. It connects to
FastH3-Omni (`reactor/fast-h3-omni`) through `ReactorProvider`, queues one
eight-second clip once the session is ready, and plays its video and audio
with `ReactorView`.

- [`vite.config.ts`](vite.config.ts): the server half. `/api/token` exchanges
  `REACTOR_API_KEY` for a token scoped to the model, so the key never reaches
  the browser. The docs show the same exchange as a Next.js route handler.
- [`src/App.tsx`](src/App.tsx): the component.

## Running it

```bash
# from the repo root, once:
mise run build:wasm
mise run build:js            # tsup -> sdks/js/dist/

# from this directory:
export REACTOR_API_KEY=...   # https://www.reactor.inc/account/api-keys
npm install
npm run dev
```

Open the printed local URL. Generation finishes first, then the clip plays.
Click **Enable sound** to hear it.
