import type {
  Capabilities as WireCapabilities,
  ClientConnectionStat,
  ClientTrackStat,
  Clip as WireClip,
  ConnectOptions,
  EncodedVideoCodec,
  FileRef,
  PixelFormat,
  ReactorMessage,
  ReactorStatus,
  SessionInfo,
  StepCommand,
  StepFrameEncoding,
  StepResult,
  TrackCapability,
  TrackMappingEntry,
} from './reactor-wasm.types';

/** A fake `ReactorClient` binding for tests — mock `./internal/wasm`'s
 *  `loadReactorWasm` to resolve `{ ReactorClient: FakeReactorClient }`, then
 *  drive it through its `emit*`/`*Calls`/`*Impl` surface instead of a real
 *  wasm client. Shared by `reactor.test.ts` and the `src/react/` test suite. */
export class FakeReactorClient {
  static instances: FakeReactorClient[] = [];
  // Set by a test right before triggering the construction it's meant for
  // (a Reactor's first connect()), then consumed once — see connectImpl's
  // own doc below for why this is a static, not an instance field.
  static nextConnectImpl: (() => Promise<void>) | undefined;

  sendCommandCalls: Array<{
    command: string;
    data: Record<string, unknown> | undefined;
    uploads: Record<string, unknown> | undefined;
  }> = [];
  requestSchemaCalls = 0;
  schemaResult: unknown = { commands: ['set_image'] };
  schemaError: Error | undefined;
  // Overridable so a test can hold requestSchema() open, to simulate a
  // stale reply landing after the client was replaced or superseded by a
  // newer refresh.
  requestSchemaImpl: (() => Promise<unknown>) | undefined;
  // The real binding's serializer hands back `null`, not `undefined`, for
  // a bodyless ack — despite its own typed signature saying otherwise. See
  // `Reactor.sendCommand()`'s normalization.
  sendCommandReply: ReactorMessage | null = { type: 'ack', data: null };

  private statusListener: ((status: ReactorStatus) => void) | undefined;
  private sessionIdListener: ((sessionId: string | undefined) => void) | undefined;
  private messageListener: ((message: ReactorMessage) => void) | undefined;
  private runtimeMessageListener: ((message: ReactorMessage) => void) | undefined;
  private errorListener: ((error: unknown) => void) | undefined;

  constructor(
    readonly options: unknown,
    readonly jwt: unknown,
  ) {
    FakeReactorClient.instances.push(this);
    // Reactor.connect() now guards against a second call while not
    // "disconnected", so a test can no longer get a handle on an
    // already-constructed client and *then* make its (second) connect()
    // hang — it has to arrange that before the first, only, connect() call
    // reaches this constructor.
    this.connectImpl = FakeReactorClient.nextConnectImpl;
    FakeReactorClient.nextConnectImpl = undefined;
  }

  // Overridable (directly, or via the static above) so a test can hold
  // connect() open — e.g. `() => someDeferred.promise` — to simulate
  // disconnect() racing an in-flight connect().
  connectImpl: (() => Promise<void>) | undefined;
  connectCalls: Array<ConnectOptions | undefined> = [];
  disconnectCalls = 0;
  reconnectCalls: unknown[] = [];
  freeCalls = 0;
  private _status: ReactorStatus = 'disconnected';

  publishTrackCalls: Array<{ name: string; track: MediaStreamTrack | null | undefined }> = [];
  unpublishTrackCalls: string[] = [];
  pauseTrackCalls: string[] = [];
  setTrackBitrateCalls: Array<{
    name: string;
    minBps: number | undefined;
    maxBps: number | undefined;
  }> = [];
  resumeTrackCalls: string[] = [];
  tracksResult: TrackCapability[] = [];
  trackMappingResult: TrackMappingEntry[] = [];
  pausedTracksResult: string[] = [];
  peerConnectionResult: RTCPeerConnection | undefined;
  trackByMidResult: MediaStreamTrack | undefined;
  streamByMidResult: MediaStream | undefined;
  trackByNameResult: MediaStreamTrack | undefined;
  streamByNameResult: MediaStream | undefined;

  private trackReceivedListener: ((name: string, mid: string | undefined) => void) | undefined;
  private capabilitiesReceivedListener: ((capabilities: WireCapabilities) => void) | undefined;
  capabilitiesResult: WireCapabilities | undefined;

  emitError(error: unknown): void {
    this.errorListener?.(error);
  }

  setJwtCalls: unknown[] = [];
  setJwt(jwt?: unknown): void {
    this.setJwtCalls.push(jwt);
  }
  async connect(options?: ConnectOptions): Promise<void> {
    this.connectCalls.push(options);
    if (this.connectImpl) {
      await this.connectImpl();
    }
    this._status = 'ready';
  }
  disconnect(): Promise<void> {
    this.disconnectCalls += 1;
    this._status = 'disconnected';
    return Promise.resolve();
  }
  reconnect(options?: unknown): Promise<void> {
    this.reconnectCalls.push(options);
    this._status = 'ready';
    return Promise.resolve();
  }
  free(): void {
    this.freeCalls += 1;
  }
  /** Test hook: what `status()` answers from now on. */
  setStatus(status: ReactorStatus): void {
    this._status = status;
  }

  status(): ReactorStatus {
    return this._status;
  }
  sessionId(): string | undefined {
    return undefined;
  }

  sendCommand(
    command: string,
    data: Record<string, unknown> | undefined,
    uploads: Record<string, unknown> | undefined,
  ): Promise<ReactorMessage | undefined> {
    this.sendCommandCalls.push({ command, data, uploads });
    return Promise.resolve(this.sendCommandReply as ReactorMessage | undefined);
  }

  requestSchema(): Promise<unknown> {
    this.requestSchemaCalls += 1;
    if (this.requestSchemaImpl) {
      return this.requestSchemaImpl();
    }
    if (this.schemaError) {
      return Promise.reject(this.schemaError);
    }
    return Promise.resolve(this.schemaResult);
  }

  requestClipCalls: number[] = [];
  requestClipResult: WireClip = {
    session_id: 'sess_1',
    kind: 'snap',
    start_marker: 0,
    end_marker: 10,
    now_marker: 10,
    predicted_ready_at_ms: 0,
    playlist_url: 'https://api.reactor.test/clips?session_id=sess_1',
  };
  requestClip(durationSeconds: number): Promise<WireClip> {
    this.requestClipCalls.push(durationSeconds);
    return Promise.resolve(this.requestClipResult);
  }

  requestRecordingCalls = 0;
  requestRecordingResult: WireClip = {
    session_id: 'sess_1',
    kind: 'recording',
    start_marker: 0,
    end_marker: 10,
    now_marker: 10,
    predicted_ready_at_ms: 0,
    playlist_url: 'https://api.reactor.test/clips?session_id=sess_1',
  };
  requestRecording(): Promise<WireClip> {
    this.requestRecordingCalls += 1;
    return Promise.resolve(this.requestRecordingResult);
  }

  sendClientStatsCalls: Array<{
    trackStats: ClientTrackStat[];
    connectionStat: ClientConnectionStat | undefined;
  }> = [];
  // Overridable so a test can simulate `sendClientStats` throwing on a
  // closing connection — the real binding throws synchronously, not a
  // rejected promise.
  sendClientStatsError: Error | undefined;
  sendClientStats(trackStats: ClientTrackStat[], connectionStat?: ClientConnectionStat): void {
    this.sendClientStatsCalls.push({ trackStats, connectionStat });
    if (this.sendClientStatsError) {
      throw this.sendClientStatsError;
    }
  }

  onStatusChanged(listener: (status: ReactorStatus) => void): void {
    this.statusListener = listener;
  }
  onSessionIdChanged(listener: (sessionId: string | undefined) => void): void {
    this.sessionIdListener = listener;
  }
  onError(listener: (error: unknown) => void): void {
    this.errorListener = listener;
  }
  onMessage(listener: (message: ReactorMessage) => void): void {
    this.messageListener = listener;
  }
  onRuntimeMessage(listener: (message: ReactorMessage) => void): void {
    this.runtimeMessageListener = listener;
  }
  onTrackReceived(listener: (name: string, mid: string | undefined) => void): void {
    this.trackReceivedListener = listener;
  }
  onCapabilitiesReceived(listener: (capabilities: WireCapabilities) => void): void {
    this.capabilitiesReceivedListener = listener;
  }

  capabilities(): WireCapabilities | undefined {
    return this.capabilitiesResult;
  }

  sessionInfoResult: SessionInfo | undefined;

  sessionInfo(): SessionInfo | undefined {
    return this.sessionInfoResult;
  }

  emitReady(): void {
    this.statusListener?.('ready');
  }
  emitConnecting(): void {
    this.statusListener?.('connecting');
  }
  emitWaiting(): void {
    this.statusListener?.('waiting');
  }
  emitDisconnected(): void {
    this.statusListener?.('disconnected');
  }
  emitSessionIdChanged(sessionId: string | undefined): void {
    this.sessionIdListener?.(sessionId);
  }
  emitMessage(message: ReactorMessage): void {
    this.messageListener?.(message);
  }
  emitRuntimeMessage(message: ReactorMessage): void {
    this.runtimeMessageListener?.(message);
  }
  emitTrackReceived(name: string, mid: string | undefined): void {
    this.trackReceivedListener?.(name, mid);
  }
  emitCapabilitiesReceived(capabilities: WireCapabilities): void {
    this.capabilitiesReceivedListener?.(capabilities);
  }

  /** Steps and stream calls, in the order they reached the binding, as
   *  `step` and `<method>:<stream id>`. */
  callLog: string[] = [];
  stepCalls: Array<{
    state: Record<string, unknown> | null | undefined;
    commands: StepCommand[] | null | undefined;
  }> = [];
  stepResult: StepResult = { step: 1, tracks: [], elapsed: 0, files: [] };
  // Overridable so a test can hold a step open or fail it.
  stepImpl: (() => Promise<StepResult>) | undefined;
  step(
    state?: Record<string, unknown> | null,
    commands?: StepCommand[] | null,
  ): Promise<StepResult> {
    this.stepCalls.push({ state, commands });
    this.callLog.push('step');
    if (this.stepImpl) {
      return this.stepImpl();
    }
    return Promise.resolve(this.stepResult);
  }

  pushVideoFrameCalls: Array<{
    name: string;
    data: Uint8Array;
    width: number;
    height: number;
    format: PixelFormat | null | undefined;
    metadata: Uint8Array | null | undefined;
    captureTimeUs: number | null | undefined;
  }> = [];
  // Overridable so a test can simulate the binding refusing a frame — the
  // real one throws synchronously.
  pushVideoFrameError: Error | undefined;
  pushVideoFrame(
    name: string,
    data: Uint8Array,
    width: number,
    height: number,
    format?: PixelFormat | null,
    metadata?: Uint8Array | null,
    captureTimeUs?: number | null,
  ): void {
    if (this.pushVideoFrameError) {
      throw this.pushVideoFrameError;
    }
    this.pushVideoFrameCalls.push({ name, data, width, height, format, metadata, captureTimeUs });
  }

  pushEncodedVideoFrameCalls: Array<{
    name: string;
    codec: EncodedVideoCodec | null | undefined;
    data: Uint8Array;
    width: number;
    height: number;
    metadata: Uint8Array | null | undefined;
    captureTimeUs: number | null | undefined;
    keyframe: boolean | null | undefined;
  }> = [];
  // Overridable so a test can simulate the binding refusing a frame — the
  // real one throws synchronously.
  pushEncodedVideoFrameError: Error | undefined;
  pushEncodedVideoFrame(
    name: string,
    codec: EncodedVideoCodec | null | undefined,
    data: Uint8Array,
    width: number,
    height: number,
    metadata?: Uint8Array | null,
    captureTimeUs?: number | null,
    keyframe?: boolean | null,
  ): void {
    if (this.pushEncodedVideoFrameError) {
      throw this.pushEncodedVideoFrameError;
    }
    this.pushEncodedVideoFrameCalls.push({ name, codec, data, width, height, metadata, captureTimeUs, keyframe });
  }

  /** The tracks whose next encoded frame must be a keyframe, as the core
   *  marks them; `takeInputKeyframeRequest` clears a track's mark. */
  inputKeyframeRequests = new Set<string>();
  takeInputKeyframeRequest(name: string): boolean {
    return this.inputKeyframeRequests.delete(name);
  }

  setCodecPreferenceCalls: Array<{ codecs: EncodedVideoCodec[] | null | undefined; track: string | null | undefined }> =
    [];
  setCodecPreference(codecs?: EncodedVideoCodec[] | null, track?: string | null): void {
    this.setCodecPreferenceCalls.push({ codecs, track });
  }

  setLocalStepCodecsCalls: Array<{ encode: EncodedVideoCodec[]; decode: EncodedVideoCodec[] }> = [];
  setLocalStepCodecs(encode: EncodedVideoCodec[], decode: EncodedVideoCodec[]): void {
    this.setLocalStepCodecsCalls.push({ encode, decode });
  }

  stepFrameEncodingsResult: Record<string, StepFrameEncoding> = {};
  /** Each `restartTrackStream` call's track, in call order. */
  restartTrackStreamCalls: string[] = [];
  restartTrackStream(name: string): void {
    this.restartTrackStreamCalls.push(name);
  }

  stepFrameEncodings(): Record<string, StepFrameEncoding> {
    return this.stepFrameEncodingsResult;
  }

  pushAudioFrameCalls: Array<{
    name: string;
    samples: Int16Array;
    sampleRate: number;
    channels: number;
  }> = [];
  pushAudioFrame(name: string, samples: Int16Array, sampleRate: number, channels: number): void {
    this.pushAudioFrameCalls.push({ name, samples, sampleRate, channels });
  }

  /** Every stream opened, in order. */
  streams: FakeStreamHandle[] = [];
  /** Thrown by the next `openStream()`, once, when set. */
  openStreamError: Error | undefined;
  openStream(name: string): FakeStreamHandle {
    const error = this.openStreamError;

    if (error) {
      this.openStreamError = undefined;
      throw error;
    }
    const stream = new FakeStreamHandle(`stream-${this.streams.length + 1}`, name, this.callLog);

    this.streams.push(stream);
    return stream;
  }

  clearStepInputsCalls = 0;
  clearStepInputs(): void {
    this.clearStepInputsCalls += 1;
  }

  /** Every `check*` call, in order, as `[method, ...args]`. */
  checkCalls: unknown[][] = [];
  // Overridable so a test can simulate the binding refusing a step or one of
  // its frames: the real checks throw synchronously what the step or push
  // would. Passes everything by default.
  checkImpl: ((method: string, ...args: unknown[]) => void) | undefined;
  private check(method: string, args: unknown[]): void {
    this.checkCalls.push([method, ...args]);
    this.checkImpl?.(method, ...args);
  }
  checkStep(state?: Record<string, unknown> | null, commands?: StepCommand[] | null): void {
    this.check('checkStep', [state, commands]);
  }
  checkVideoFrame(
    name: string,
    byteLength: number,
    width: number,
    height: number,
    format?: PixelFormat | null,
  ): void {
    this.check('checkVideoFrame', [name, byteLength, width, height, format]);
  }
  checkEncodedVideoFrame(
    name: string,
    codec: EncodedVideoCodec | null | undefined,
    byteLength: number,
    width: number,
    height: number,
    captureTimeUs?: number | null,
  ): void {
    this.check('checkEncodedVideoFrame', [name, codec, byteLength, width, height, captureTimeUs]);
  }
  checkAudioFrame(name: string, samples: Int16Array, channels: number): void {
    this.check('checkAudioFrame', [name, samples, channels]);
  }

  // Overridable so a test can fail a specific publish call, e.g. to
  // simulate one of two concurrent publishTrack() calls rejecting.
  publishTrackImpl:
    | ((name: string, track: MediaStreamTrack | null | undefined) => Promise<void>)
    | undefined;
  publishTrack(name: string, track?: MediaStreamTrack | null): Promise<void> {
    this.publishTrackCalls.push({ name, track });
    if (this.publishTrackImpl) {
      return this.publishTrackImpl(name, track);
    }
    return Promise.resolve();
  }
  unpublishTrack(name: string): Promise<void> {
    this.unpublishTrackCalls.push(name);
    return Promise.resolve();
  }
  setTrackBitrate(name: string, minBps?: number, maxBps?: number): Promise<void> {
    this.setTrackBitrateCalls.push({ name, minBps, maxBps });
    return Promise.resolve();
  }

  pauseTrack(name: string): Promise<void> {
    this.pauseTrackCalls.push(name);
    return Promise.resolve();
  }
  resumeTrack(name: string): Promise<void> {
    this.resumeTrackCalls.push(name);
    return Promise.resolve();
  }
  tracks(): TrackCapability[] {
    return this.tracksResult;
  }
  trackMapping(): TrackMappingEntry[] {
    return this.trackMappingResult;
  }
  pausedTracks(): string[] {
    return this.pausedTracksResult;
  }
  getPeerConnection(): RTCPeerConnection | undefined {
    return this.peerConnectionResult;
  }
  getTrackByMid(): MediaStreamTrack | undefined {
    return this.trackByMidResult;
  }
  getStreamByMid(): MediaStream | undefined {
    return this.streamByMidResult;
  }
  getTrackByName(): MediaStreamTrack | undefined {
    return this.trackByNameResult;
  }
  getStreamByName(): MediaStream | undefined {
    return this.streamByNameResult;
  }

  uploadFileCalls: Array<{ file: Blob; name: string | undefined }> = [];
  uploadFileResult: FileRef = {
    upload_id: 'up_1',
    name: 'upload',
    mime_type: 'application/octet-stream',
    size: 0,
  };
  uploadFile(file: Blob, name: string | undefined): Promise<FileRef> {
    this.uploadFileCalls.push({ file, name });
    return Promise.resolve(this.uploadFileResult);
  }
}

/** A fake `StreamHandle`, recording each call into its client's `callLog`
 *  and its own lists. */
export class FakeStreamHandle {
  writeAudioCalls: Array<{ samples: Int16Array; sampleRate: number; channels: number }> = [];
  writeVideoCalls: Array<{
    data: Uint8Array;
    width: number;
    height: number;
    format: PixelFormat | null | undefined;
    captureTimeUs: number | null | undefined;
  }> = [];
  endCalls = 0;
  freeCalls = 0;
  /** Thrown by every write and end, when set. */
  error: Error | undefined;

  constructor(
    private readonly streamId: string,
    private readonly track: string,
    private readonly log: string[],
  ) {}

  id(): string {
    return this.streamId;
  }
  trackName(): string {
    return this.track;
  }
  writeAudio(samples: Int16Array, sampleRate: number, channels: number): void {
    this.log.push(`writeAudio:${this.streamId}`);
    this.throwIfFailing();
    this.writeAudioCalls.push({ samples, sampleRate, channels });
  }
  writeVideo(
    data: Uint8Array,
    width: number,
    height: number,
    format?: PixelFormat | null,
    captureTimeUs?: number | null,
  ): void {
    this.log.push(`writeVideo:${this.streamId}`);
    this.throwIfFailing();
    this.writeVideoCalls.push({ data, width, height, format, captureTimeUs });
  }
  end(): void {
    this.log.push(`end:${this.streamId}`);
    this.throwIfFailing();
    this.endCalls += 1;
  }
  free(): void {
    this.log.push(`free:${this.streamId}`);
    this.freeCalls += 1;
  }

  private throwIfFailing(): void {
    if (this.error) {
      throw this.error;
    }
  }
}
