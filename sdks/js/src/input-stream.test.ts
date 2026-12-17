import { beforeEach, describe, expect, it, vi } from 'vitest';
import { InvalidStateError, StreamRefusedError } from './errors';
import { FakeReactorClient } from './internal/fake-reactor-client';

vi.mock('./internal/wasm', () => ({
  loadReactorWasm: () => Promise.resolve({ ReactorClient: FakeReactorClient }),
}));

// Import after the mock so `Reactor` picks up the faked wasm loader.
const { Reactor } = await import('./reactor');
const { InputStream } = await import('./input-stream');

async function connected(generation?: 'streamed' | 'stepped') {
  const reactor = new Reactor({ modelName: 'test-model', ...(generation ? { generation } : {}) });

  await reactor.connect();
  const client = FakeReactorClient.instances.at(-1);

  if (!client) {
    throw new Error('no FakeReactorClient was constructed');
  }
  return { reactor, client };
}

/** The binding's rejected-call shape: an `Error` with the core's details
 *  `Object.assign`ed on. */
function bindingError(code: string, message: string) {
  return Object.assign(new Error(message), {
    name: 'ReactorError',
    code,
    recoverable: false,
    operation: 'writeStream',
    stream_id: 'stream-1',
    timestamp_ms: 1,
  });
}

beforeEach(() => {
  FakeReactorClient.instances = [];
});

describe('openStream', () => {
  it('opens a stream on an input track without publishing it', async () => {
    const { reactor, client } = await connected();

    const stream = reactor.openStream('mic');

    expect(stream).toBeInstanceOf(InputStream);
    expect(stream.id).toBe('stream-1');
    expect(stream.trackName).toBe('mic');
    expect(client.streams.map((s) => s.trackName())).toEqual(['mic']);
  });

  it('throws an InvalidStateError before connecting', () => {
    const reactor = new Reactor({ modelName: 'test-model' });

    expect(() => reactor.openStream('mic')).toThrow(InvalidStateError);
    expect(reactor.getLastError()).toBeInstanceOf(InvalidStateError);
  });

  it("throws the binding's refusal typed", async () => {
    const { reactor, client } = await connected();

    client.openStreamError = bindingError('INVALID_STATE', "the runtime takes no streams on 'mic'");

    expect(() => reactor.openStream('mic')).toThrow(/takes no streams/);
    expect(reactor.getLastError()).toBeInstanceOf(InvalidStateError);
  });
});

describe('InputStream', () => {
  it('writes audio with its format, and ends', async () => {
    const { reactor, client } = await connected();
    const stream = reactor.openStream('mic');
    const samples = new Int16Array([1, -1, 2, -2]);

    await stream.write({ samples, sampleRate: 24000, channels: 2 });
    await stream.write({ samples: new Int16Array([3]), sampleRate: 24000 });
    await stream.end();

    const handle = client.streams[0]!;

    expect(handle.writeAudioCalls).toEqual([
      { samples, sampleRate: 24000, channels: 2 },
      { samples: new Int16Array([3]), sampleRate: 24000, channels: 1 },
    ]);
    expect(handle.endCalls).toBe(1);
  });

  it('writes a picture in its own layout, with its capture time', async () => {
    const { reactor, client } = await connected();
    const stream = reactor.openStream('camera');
    const data = new Uint8Array([1, 2, 3, 4, 5, 6]);

    await stream.write({ data, width: 2, height: 1, format: 'rgb' }, { captureTimeUs: 42 });

    expect(client.streams[0]!.writeVideoCalls).toEqual([
      { data, width: 2, height: 1, format: 'rgb', captureTimeUs: 42 },
    ]);
  });

  it('rejects a write the binding refuses, typed, and records it', async () => {
    const { reactor, client } = await connected();
    const stream = reactor.openStream('mic');

    client.streams[0]!.error = bindingError('stream_refused', "the runtime refused stream 'stream-1'");

    await expect(stream.write({ samples: new Int16Array([1]), sampleRate: 24000 })).rejects.toBeInstanceOf(
      StreamRefusedError,
    );
    await expect(stream.end()).rejects.toBeInstanceOf(StreamRefusedError);
    expect(reactor.getLastError()).toBeInstanceOf(StreamRefusedError);
  });

  it('keeps its place among steps: a write called before a step goes first', async () => {
    const { reactor, client } = await connected('stepped');
    const stream = reactor.openStream('mic');

    const write = stream.write({ samples: new Int16Array([1]), sampleRate: 24000 });
    const step = reactor.step();
    const after = stream.write({ samples: new Int16Array([2]), sampleRate: 24000 });

    await Promise.all([write, step, after]);

    expect(client.callLog).toEqual(['writeAudio:stream-1', 'step', 'writeAudio:stream-1']);
  });

  it('closes after the calls before it, once, and refuses calls after', async () => {
    const { reactor, client } = await connected();
    const stream = reactor.openStream('mic');

    const write = stream.write({ samples: new Int16Array([1]), sampleRate: 24000 });

    stream.close();
    stream.close();
    await write;
    await expect(stream.write({ samples: new Int16Array([2]), sampleRate: 24000 })).rejects.toBeInstanceOf(
      InvalidStateError,
    );
    await expect(stream.end()).rejects.toThrow(/is closed/);
    await vi.waitFor(() => expect(client.streams[0]!.freeCalls).toBe(1));

    expect(client.callLog).toEqual(['writeAudio:stream-1', 'free:stream-1']);
  });
});
