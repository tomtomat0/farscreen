/** Bridge between the hidden capture window and the main process. Sandboxed: electron only. */
import { contextBridge, ipcRenderer } from 'electron'
import { ENGINE_CHANNELS } from '../shared/engine.ts'
import type { EngineRequest } from '../shared/engine.ts'
import type { EngineBridge } from '../shared/ipc.ts'

const bridge: EngineBridge = {
  onRequest(listener) {
    ipcRenderer.on(ENGINE_CHANNELS.request, (_event, request: EngineRequest) => listener(request))
  },
  sendEvent: event => ipcRenderer.send(ENGINE_CHANNELS.event, event),
  sendChunk: (pipelineId, meta, data) => ipcRenderer.send(ENGINE_CHANNELS.chunk, pipelineId, meta, data),
  sendPcm: (pipelineId, meta, data) => ipcRenderer.send(ENGINE_CHANNELS.pcm, pipelineId, meta, data),
  sendEncoded: (pipelineId, meta, data) => ipcRenderer.send(ENGINE_CHANNELS.encoded, pipelineId, meta, data),
  prepareCapture: target => ipcRenderer.invoke(ENGINE_CHANNELS.prepareCapture, target),
}

contextBridge.exposeInMainWorld('farscreenEngine', bridge)
