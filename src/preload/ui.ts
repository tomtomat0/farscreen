/** Bridge between the app's own windows and the main process. Runs sandboxed. */
import { contextBridge, ipcRenderer, webUtils } from 'electron'
import type { IpcRendererEvent } from 'electron'
import { UI_CHANNELS } from '../shared/ipc.ts'
import type { UiBridge, UiSignal } from '../shared/ipc.ts'
import type { AppState } from '../shared/model.ts'

function subscribe<T>(channel: string, listener: (value: T) => void): () => void {
  const wrapped = (_event: IpcRendererEvent, value: T): void => listener(value)
  ipcRenderer.on(channel, wrapped)
  return () => {
    ipcRenderer.removeListener(channel, wrapped)
  }
}

const bridge: UiBridge = {
  windowKind: new URLSearchParams(location.search).get('window') === 'settings' ? 'settings' : 'panel',
  getState: () => ipcRenderer.invoke(UI_CHANNELS.getState),
  onState: listener => subscribe<AppState>(UI_CHANNELS.state, listener),
  onSignal: listener => subscribe<UiSignal>(UI_CHANNELS.signal, listener),
  command: command => ipcRenderer.invoke(UI_CHANNELS.command, command),
  pathForFile: file => {
    try {
      return webUtils.getPathForFile(file)
    } catch {
      return ''
    }
  },
}

contextBridge.exposeInMainWorld('farscreen', bridge)
