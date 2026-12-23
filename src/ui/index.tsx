/** Entry of both windows; `window.farscreen.windowKind` decides which one this is. */
import { render } from 'preact'
import type { JSX } from 'preact'
import { useCallback, useEffect, useRef, useState } from 'preact/hooks'
import type { Command, CommandResult } from '../shared/commands.ts'
import type { AppState, CaptureSource } from '../shared/model.ts'
import { createMockBridge, mockThumb } from './mock.ts'
import { Panel } from './panel.tsx'
import { AppProvider, Icon, IconButton } from './parts.tsx'
import { SettingsWindow } from './settings.tsx'

type ThumbUrl = (source: CaptureSource, state: AppState) => string

const serverThumb: ThumbUrl = (source, { server }) =>
  server.port === 0 || source.thumbVersion === 0
    ? ''
    : `http://127.0.0.1:${server.port}/api/thumb/${encodeURIComponent(source.sourceId)}?k=${encodeURIComponent(server.localKey)}&v=${source.thumbVersion}`

function App({ thumbUrl }: { thumbUrl: ThumbUrl }): JSX.Element | null {
  const [state, setState] = useState<AppState | null>(null)
  const [problem, setProblem] = useState<string | null>(null)
  const bridge = window.farscreen

  useEffect(() => {
    let pushed = false
    const off = bridge.onState(next => {
      pushed = true
      setState(next)
    })
    // A push that arrives first is newer than this answer.
    bridge.getState().then(first => {
      if (!pushed) setState(first)
    }, () => setProblem('Farscreen does not answer. Quit it and open it again.'))
    const offSignal = bridge.onSignal(signal => {
      if (signal.type === 'shown') void bridge.command({ type: 'sources.refresh' }).catch(() => undefined)
    })
    return () => {
      off()
      offSignal()
    }
  }, [bridge])

  const run = useCallback(async (command: Command, quiet?: boolean): Promise<CommandResult> => {
    let result: CommandResult
    try {
      result = await bridge.command(command)
    } catch {
      result = { ok: false, error: 'Farscreen does not answer. Quit it and open it again.', errorCode: 'internal' }
    }
    // Needing a code or password is not a failure: the prompt for it opens by itself.
    if (!result.ok && !quiet && result.errorCode !== 'cancelled' && result.errorCode !== 'auth-required') setProblem(result.error ?? 'That did not work.')
    return result
  }, [bridge])

  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined)
  useEffect(() => {
    clearTimeout(timer.current)
    if (problem) timer.current = setTimeout(() => setProblem(null), 8000)
    return () => clearTimeout(timer.current)
  }, [problem])

  const theme = state?.settings.theme ?? 'system'
  useEffect(() => {
    if (theme === 'system') delete document.documentElement.dataset.theme
    else document.documentElement.dataset.theme = theme
  }, [theme])

  const platform = state?.platform
  useEffect(() => {
    if (platform) document.documentElement.dataset.platform = platform
  }, [platform])

  return (
    <>
      {state && (
        <AppProvider value={{ state, run, thumb: source => thumbUrl(source, state) }}>
          {bridge.windowKind === 'settings' ? <SettingsWindow /> : <Panel />}
        </AppProvider>
      )}
      <div class="problem-area" role="alert">
        {/* The same text may already be shown as a notice by the service that failed. */}
        {problem && !state?.notices.some(n => n.text === problem) && (
          <div class="notice error problem">
            <Icon name="warning" />
            <p>{problem}</p>
            <IconButton icon="close" size={14} label="Dismiss" onClick={() => setProblem(null)} />
          </div>
        )}
      </div>
    </>
  )
}

const root = document.getElementById('root')
if (root) {
  let thumbUrl = serverThumb
  // Development only: the production build drops this branch and the whole mock.
  if (process.env.FARSCREEN_DEV && !window.farscreen) {
    window.farscreen = createMockBridge(new URLSearchParams(location.search))
    thumbUrl = mockThumb
  }
  if (window.farscreen) {
    document.documentElement.dataset.window = window.farscreen.windowKind
    document.title = window.farscreen.windowKind === 'settings' ? 'Farscreen settings' : 'Farscreen'
    render(<App thumbUrl={thumbUrl} />, root)
  } else {
    root.textContent = 'This page only works inside the Farscreen app.'
  }
}
