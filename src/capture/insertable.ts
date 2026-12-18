/** Chromium's window-scope versions of the track processor/generator (not in the DOM typings). */

interface Processor {
  readonly readable: ReadableStream<VideoFrame>
}
export interface VideoTrackGenerator extends MediaStreamTrack {
  readonly writable: WritableStream<VideoFrame>
}

const scope = globalThis as unknown as {
  MediaStreamTrackProcessor: new (init: { track: MediaStreamTrack; maxBufferSize?: number }) => Processor
  MediaStreamTrackGenerator: new (init: { kind: 'video' }) => VideoTrackGenerator
}

export function readFrames(track: MediaStreamTrack): ReadableStreamDefaultReader<VideoFrame> {
  return new scope.MediaStreamTrackProcessor({ track, maxBufferSize: 2 }).readable.getReader()
}

export function createVideoTrack(): VideoTrackGenerator {
  return new scope.MediaStreamTrackGenerator({ kind: 'video' })
}
