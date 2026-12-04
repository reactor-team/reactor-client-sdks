# 00 — Quickstart

The code the [docs quickstart](https://docs.reactor.inc/quickstart) shows for
JavaScript, kept here so CI type-checks it against the SDK. It connects to
FastH3-Omni (`reactor/fast-h3-omni`), queues one eight-second clip, and plays
its video and audio in a `<video>` element.

- [`vite.config.ts`](vite.config.ts): the server half. `/api/token` exchanges
  `REACTOR_API_KEY` for a token scoped to the model, so the key never reaches
  the browser.
- [`src/main.ts`](src/main.ts): the browser half. Connect, enable autoplay,
  queue the clip, attach both output tracks to the `<video>`.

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
It starts muted so the browser can autoplay; unmute it with the player
controls to hear it.
