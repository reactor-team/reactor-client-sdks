// 00 — Quickstart: the code the docs quickstart shows, kept here so CI checks
// it against the SDK. FastH3-Omni generates an eight-second clip with sound,
// then streams its video and audio into one <video> element.
//
//   export REACTOR_API_KEY=...
//   npm run dev
//
// Docs: https://docs.reactor.inc/quickstart
//       https://docs.reactor.inc/model-api-reference/fast-h3-omni/overview
import { getToken } from './get-token';

// docs:start quickstart
import { Reactor } from '@reactor-team/js-sdk';

const video = document.querySelector('video')!;
const stream = new MediaStream();

video.srcObject = stream;

const reactor = new Reactor({ modelName: 'reactor/fast-h3-omni' });

reactor.on('trackReceived', (name: string, track: MediaStreamTrack) => {
  if (name !== 'main_video' && name !== 'main_audio') {
    return;
  }
  stream.addTrack(track);
  void video.play().catch(console.error);
});

reactor.on('error', console.error);

let queued = false;

reactor.on('statusChanged', async (status: string) => {
  if (status !== 'ready' || queued) {
    return;
  }
  queued = true;
  const autoplay = await reactor.sendCommand('set_autoplay', { enabled: true });

  // set_autoplay replies { enabled }, so undefined means the model refused it.
  if (autoplay === undefined) {
    return;
  }
  await reactor.sendCommand('enqueue', {
    prompt: 'A river winds through an alpine valley. The camera glides forward as water rushes and birds call.',
    seconds: 8,
  });
});

const jwt = await getToken(); // fetch the token minted on your server

await reactor.connect(jwt);
// docs:end quickstart
