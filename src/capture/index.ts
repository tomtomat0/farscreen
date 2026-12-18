/** Entry point of the hidden capture window: executes EngineRequests from the main process. */
import type { EngineCapabilities, EngineRequest } from '../shared/engine.ts'
import { canEncodeH264 } from './encoded-output.ts'
import { listFormats } from './formats.ts'
import { Pipeline } from './pipeline.ts'
import type { PipelineSink } from './pipeline.ts'
import { Previews } from './previews.ts'
import { codecNames } from './sdp.ts'
import { log } from './util.ts'

const bridge = window.farscreenEngine
const pipelines = new Map<string, Pipeline>()
const previews = new Previews(event => bridge.sendEvent(event))

const sink: PipelineSink = {
  event: event => bridge.sendEvent(event),
  chunk: (id, meta, data) => bridge.sendChunk(id, meta, data),
  pcm: (id, meta, data) => bridge.sendPcm(id, meta, data),
  encoded: (id, meta, data) => bridge.sendEncoded(id, meta, data),
}

/** Probed once: WebCodecs answers asynchronously. */
const encodedVideoCodecs = canEncodeH264().then(
  (ok): Array<'h264'> => (ok ? ['h264'] : []),
  (): Array<'h264'> => [],
)

async function capabilities(): Promise<EngineCapabilities> {
  return {
    recorderFormats: listFormats(mime => MediaRecorder.isTypeSupported(mime)),
    systemAudio: /Windows/.test(navigator.userAgent),
    rtcVideoCodecs: codecNames(RTCRtpSender.getCapabilities('video')?.codecs ?? []),
    encodedVideoCodecs: await encodedVideoCodecs,
  }
}

const sendReady = (): void => {
  void capabilities().then(c => bridge.sendEvent({ ev: 'ready', capabilities: c }))
}

function handle(request: EngineRequest): void {
  switch (request.op) {
    case 'start': {
      const { spec } = request
      pipelines.get(spec.id)?.stop()
      const pipeline: Pipeline = new Pipeline(spec, sink, () => {
        if (pipelines.get(spec.id) === pipeline) pipelines.delete(spec.id)
      })
      pipelines.set(spec.id, pipeline)
      pipeline.start()
      return
    }
    case 'stop':
      return pipelines.get(request.pipelineId)?.stop()
    case 'update': {
      const { input, video, audio } = request
      return pipelines.get(request.pipelineId)?.update({ input, video, audio })
    }
    case 'setPaused':
      return pipelines.get(request.pipelineId)?.setPaused(request.paused)
    case 'restartRecorder':
      return pipelines.get(request.pipelineId)?.restartRecorder()
    case 'keyFrame':
      return pipelines.get(request.pipelineId)?.keyFrame()
    case 'rtcSignal':
      return pipelines.get(request.pipelineId)?.rtcSignal(request.signal)
    case 'player':
      return pipelines.get(request.pipelineId)?.player(request.action)
    case 'capabilities':
      return sendReady()
    case 'previews':
      return previews.set(request.sourceIds, request.intervalMs, request.maxWidth)
  }
}

window.addEventListener('error', event => log('error', 'uncaught error in the engine', event.error ?? event.message))
window.addEventListener('unhandledrejection', event => log('error', 'unhandled rejection in the engine', event.reason))

bridge.onRequest(request => {
  try {
    handle(request)
  } catch (err) {
    log('error', `request ${request.op} failed`, err)
  }
})
sendReady()
