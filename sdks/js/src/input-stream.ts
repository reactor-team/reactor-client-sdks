import { InvalidStateError, type ReactorError } from './errors';
import { holdFrame, isAudioFrame, toPixels } from './internal/push-frames';
import type { StreamHandle } from './internal/reactor-wasm.types';
import type { PushFrame } from './types';

/** Per-picture extras for `InputStream.write()`. */
export interface StreamWriteOptions {
  /** When the picture was captured, in microseconds. */
  captureTimeUs?: number;
}

/** What a stream needs from the `Reactor` that opened it. */
export interface StreamHost {
  /** Runs `task` in the `Reactor`'s push line, so a write keeps its place
   *  among the pushes and steps called around it. */
  enqueue(task: () => Promise<void> | void): Promise<void>;
  /** Wraps a failure as the `Reactor` reports it, recorded as its last. */
  captureError(cause: unknown): ReactorError;
}

/**
 * A stream on one input track, from `Reactor.openStream()`: a run of frames
 * with a start and an end, sent on the data channel as fast as you have them.
 * The model reads each frame tagged with the stream's `id`, then an end frame.
 * Experimental: may change in a minor release.
 *
 * ```ts
 * const reply = reactor.openStream('agent_audio');
 * for await (const samples of tts.synthesize(text)) {
 *   await reply.write({ samples, sampleRate: 24000 });
 * }
 * await reply.end();
 * reply.close();
 * ```
 *
 * The first `write()` starts the stream, and fixes an audio stream's sample
 * rate and channel count for every later write. `end()` ends it; so does its
 * connection closing, after which a write rejects with an
 * `InvalidStateError`. A write that fails rejects and sends nothing. When the
 * runtime refuses the stream (a fifth open on the track, or a track another
 * client holds), the `error` event reports a `StreamRefusedError` naming the
 * stream, and every later `write()` and `end()` rejects with it.
 *
 * Writes and `end()` keep their call order, among themselves and with the
 * `Reactor`'s pushes and steps: a `step()` waits for every write called
 * before it. `close()` releases the stream once the calls before it are
 * done, ending it when it sent frames and has not ended.
 */
export class InputStream {
  /** The stream's id, as the model reads it in each frame's metadata and as
   *  a `StreamRefusedError` names it. */
  readonly id: string;
  /** The input track the stream feeds. */
  readonly trackName: string;
  private readonly handle: StreamHandle;
  private readonly host: StreamHost;
  private closed = false;

  /** Not for callers: `Reactor.openStream()` builds one. */
  constructor(handle: StreamHandle, host: StreamHost) {
    this.handle = handle;
    this.host = host;
    this.id = handle.id();
    this.trackName = handle.trackName();
  }

  /**
   * Sends one piece of the stream, in what `Reactor.pushFrame()` takes for
   * the track's kind. Audio: `{ samples, sampleRate, channels? }`,
   * interleaved `Int16Array` PCM from 8000 to 192000 Hz with 1 to 8
   * channels; the runtime resamples it to the track's rate, and a piece
   * larger than one data-channel message is sent as several. Video: a
   * `VideoFrame` (cloned when called; the caller keeps theirs), an
   * `ImageData` or `{ data, width, height, format? }`, sent as RGB in one
   * message, stamped with `options.captureTimeUs` when given; a stream's
   * pictures carry the stream's metadata, not a tag of their own.
   *
   * Rejects with an `InvalidStateError` for a frame of the other kind, a
   * format the stream cannot take, a stream that has ended, whose connection
   * closed, or that was closed; a `StreamRefusedError` for a refused stream;
   * a `MessageTooLargeError` for a picture larger than one message; a
   * `DisconnectedError` while the session is not ready.
   */
  async write(frame: PushFrame, options: StreamWriteOptions = {}): Promise<void> {
    let held: ReturnType<typeof holdFrame>;

    try {
      this.assertOpen('write');
      held = holdFrame(frame);
    } catch (cause) {
      throw this.host.captureError(cause);
    }
    return this.run(async () => {
      let pixels;

      try {
        pixels = isAudioFrame(held.frame) ? undefined : await toPixels(held.frame);
      } finally {
        held.release();
      }
      if (pixels) {
        const { data, width, height, format } = pixels;

        this.handle.writeVideo(data, width, height, format, options.captureTimeUs ?? null);
      } else if (isAudioFrame(frame)) {
        this.handle.writeAudio(frame.samples, frame.sampleRate, frame.channels ?? 1);
      }
    });
  }

  /** Ends the stream: the model reads its end frame after its last one. A
   *  stream that sent nothing, or has ended, resolves and sends nothing.
   *  Rejects with a `StreamRefusedError` for a refused stream, and a
   *  `DisconnectedError` while the session is not ready, leaving it open. */
  async end(): Promise<void> {
    try {
      this.assertOpen('end');
    } catch (cause) {
      throw this.host.captureError(cause);
    }
    return this.run(() => this.handle.end());
  }

  /** Releases the stream once the writes and `end()` called before it are
   *  done, ending it when it sent frames and has not ended. Calls after it
   *  reject; closing again does nothing. */
  close(): void {
    if (this.closed) {
      return;
    }
    this.closed = true;
    void this.host.enqueue(() => this.handle.free()).catch(() => undefined);
  }

  private async run(task: () => Promise<void> | void): Promise<void> {
    try {
      await this.host.enqueue(task);
    } catch (cause) {
      throw this.host.captureError(cause);
    }
  }

  private assertOpen(operation: string): void {
    if (this.closed) {
      throw new InvalidStateError(`${operation}(): stream '${this.id}' on '${this.trackName}' is closed`, {
        operation,
      });
    }
  }
}
