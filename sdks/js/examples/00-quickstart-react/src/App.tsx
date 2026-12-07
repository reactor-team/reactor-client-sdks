// 00 — Quickstart (React): the component the docs quickstart shows, kept here
// so CI checks it against the SDK. FastH3-Omni generates an eight-second clip
// with sound; `ReactorView` plays its video and audio.
//
// Docs: https://docs.reactor.inc/quickstart
//       https://docs.reactor.inc/model-api-reference/fast-h3-omni/overview

// docs:start quickstart
import { useEffect, useRef, useState } from 'react';
import { ReactorProvider, ReactorView, useReactor } from '@reactor-team/js-sdk';

async function getToken() {
  const r = await fetch('/api/token', { method: 'POST', cache: 'no-store' });

  if (!r.ok) {
    throw new Error('Could not create a session token');
  }
  const { jwt } = await r.json();

  return jwt;
}

function AutoStart() {
  const { status, sendCommand } = useReactor((s) => s);
  const queued = useRef(false);

  useEffect(() => {
    if (status !== 'ready' || queued.current) {
      return;
    }
    queued.current = true;

    async function queueClip() {
      const autoplay = await sendCommand('set_autoplay', { enabled: true });

      // set_autoplay replies { enabled }, so undefined means the model refused it.
      if (autoplay === undefined) {
        return;
      }
      await sendCommand('enqueue', {
        prompt: 'A river winds through an alpine valley. The camera glides forward as water rushes and birds call.',
        seconds: 8,
      });
    }

    void queueClip();
  }, [status, sendCommand]);

  return null;
}

export default function App() {
  const [muted, setMuted] = useState(true);
  const [token, setToken] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const tokenRequest = useRef<Promise<string> | null>(null);

  useEffect(() => {
    let active = true;

    tokenRequest.current ??= getToken();
    tokenRequest.current.then(
      (jwt) => {
        if (active) {
          setToken(jwt);
        }
      },
      (err: Error) => {
        if (active) {
          setError(err.message);
        }
      },
    );
    return () => {
      active = false;
    };
  }, []);

  if (error) {
    return <p role="alert">{error}</p>;
  }
  if (!token) {
    return <p>Connecting…</p>;
  }

  return (
    <ReactorProvider modelName="reactor/fast-h3-omni" jwtToken={token} connectOptions={{ autoConnect: true }}>
      <ReactorView track="main_video" audioTrack="main_audio" muted={muted} className="w-full aspect-video" />
      <button onClick={() => setMuted(!muted)}>{muted ? 'Enable sound' : 'Mute'}</button>
      <AutoStart />
    </ReactorProvider>
  );
}
// docs:end quickstart
