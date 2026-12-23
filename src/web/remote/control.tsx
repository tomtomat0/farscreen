/** "Control" view: trackpad, mouse buttons, typing and special keys. Shown only when the computer allows input. */
import type { JSX } from 'preact'
import { useEffect, useMemo, useRef } from 'preact/hooks'
import type { RemoteKey } from '../../shared/commands.ts'
import { InputBatcher, TrackpadGestures } from './gestures.ts'
import type { RemoteState } from '../../shared/web.ts'
import { KEY_LABEL, modifierLabel, splitText } from './logic.ts'
import type { Modifier } from './logic.ts'
import { Button, Icon, IconButton, useBox, useRemote } from './parts.tsx'
import type { IconName } from './parts.tsx'

const MODIFIERS: Modifier[] = ['ctrl', 'alt', 'shift', 'meta']
const EDIT_KEYS: RemoteKey[] = ['Escape', 'Tab', 'Backspace', 'Delete', 'Enter', 'Space']
const NAV_KEYS: RemoteKey[] = ['Home', 'PageUp', 'End', 'PageDown']
const MEDIA_KEYS: Array<{ key: RemoteKey; icon: IconName }> = [
  { key: 'MediaPreviousTrack', icon: 'previous' }, { key: 'MediaPlayPause', icon: 'play' }, { key: 'MediaNextTrack', icon: 'next' },
]
const VOLUME_KEYS: RemoteKey[] = ['VolumeDown', 'VolumeMute', 'VolumeUp']
const FUNCTION_KEYS: RemoteKey[] = ['F5', 'F11']

export function ControlView(p: { platform: RemoteState['platform'] }): JSX.Element {
  const ctl = useRemote().ctl
  const batcher = useMemo(
    () => new InputBatcher(c => ctl.input(c), fn => {
      if (typeof requestAnimationFrame === 'function') requestAnimationFrame(() => fn())
      else setTimeout(fn, 16)
    }),
    [ctl],
  )
  useEffect(() => () => batcher.close(), [batcher])
  return (
    <div class="view-body control">
      <Trackpad batcher={batcher} />
      <Keyboard batcher={batcher} platform={p.platform} />
    </div>
  )
}

function eventTime(e: PointerEvent): number {
  return Number.isFinite(e.timeStamp) && e.timeStamp > 0 ? e.timeStamp : Date.now()
}

function Trackpad(p: { batcher: InputBatcher }): JSX.Element {
  const ctl = useRemote().ctl
  const batcher = p.batcher
  const pad = useRef<HTMLDivElement>(null)
  const holding = useBox(false)
  const touched = useBox(false)
  const holdingRef = useRef(false)
  holdingRef.current = holding.v

  const gestures = useMemo(
    () => new TrackpadGestures({
      move: (dx, dy) => batcher.move(dx, dy),
      scroll: (dx, dy) => batcher.scroll(dx, dy),
      click: button => batcher.now({ type: 'input.pointerButton', button, action: 'click' }),
      longPress: () => {
        try {
          if (typeof navigator.vibrate === 'function') navigator.vibrate(15)
        } catch {
          // not supported
        }
      },
    }),
    [batcher],
  )

  useEffect(() => {
    const el = pad.current
    if (!el) return
    // iOS ignores touch-action for page bounce; this keeps the page still under the finger.
    const stop = (e: TouchEvent): void => {
      if (e.cancelable) e.preventDefault()
    }
    el.addEventListener('touchmove', stop, { passive: false })
    el.addEventListener('touchstart', stop, { passive: false })
    return () => {
      el.removeEventListener('touchmove', stop)
      el.removeEventListener('touchstart', stop)
      gestures.cancel()
      // Never leave the computer's mouse button held down (the batcher may be closed already).
      if (holdingRef.current) ctl.input({ type: 'input.pointerButton', button: 'left', action: 'up' })
    }
  }, [gestures])

  return (
    <section class="pad-section" aria-label="Trackpad">
      <div
        ref={pad} class={`trackpad ${touched.v ? 'touched' : ''}`} role="application"
        aria-label="Trackpad. Move one finger to move the pointer, tap to click, hold for a right click, use two fingers to scroll."
        onPointerDown={e => {
          if (e.pointerType === 'mouse' && e.button !== 0) return
          try {
            e.currentTarget.setPointerCapture(e.pointerId)
          } catch {
            // capture is optional
          }
          touched.set(true)
          gestures.down(e.pointerId, e.clientX, e.clientY, eventTime(e))
        }}
        onPointerMove={e => gestures.move(e.pointerId, e.clientX, e.clientY, eventTime(e))}
        onPointerUp={e => {
          gestures.up(e.pointerId, eventTime(e))
          if (gestures.active === 0) touched.set(false)
        }}
        onPointerCancel={() => {
          gestures.cancel()
          touched.set(false)
        }}
        onContextMenu={e => e.preventDefault()}
      >
        <p class="pad-hint" aria-hidden="true">
          Move one finger to move the pointer<br />Tap to click, hold for a right click<br />Two fingers to scroll
        </p>
      </div>
      <div class="mouse-buttons">
        <Button onClick={() => batcher.now({ type: 'input.pointerButton', button: 'left', action: 'click' })}>Click</Button>
        <Button
          class={holding.v ? 'toggle-on' : ''} pressed={holding.v}
          onClick={() => {
            const next = !holding.v
            holding.set(next)
            batcher.now({ type: 'input.pointerButton', button: 'left', action: next ? 'down' : 'up' })
          }}
        >
          {holding.v ? 'Let go' : 'Hold to drag'}
        </Button>
        <Button onClick={() => batcher.now({ type: 'input.pointerButton', button: 'right', action: 'click' })}>Right click</Button>
      </div>
    </section>
  )
}

function Keyboard(p: { batcher: InputBatcher; platform: RemoteState['platform'] }): JSX.Element {
  const batcher = p.batcher
  const text = useBox('')
  const mods = useBox<Modifier[]>([])
  const field = useRef<HTMLInputElement>(null)

  const press = (key: RemoteKey): void => {
    batcher.now(mods.v.length > 0 ? { type: 'input.key', key, modifiers: mods.v } : { type: 'input.key', key })
    // Held keys apply to one key press, like sticky keys.
    if (mods.v.length > 0) mods.set([])
  }
  const sendText = (): void => {
    if (!text.v) return
    for (const part of splitText(text.v)) batcher.now({ type: 'input.text', text: part })
    text.set('')
  }
  const toggle = (m: Modifier): void => {
    mods.set(mods.v.indexOf(m) >= 0 ? mods.v.filter(x => x !== m) : mods.v.concat(m))
  }

  return (
    <section class="section keys" aria-labelledby="keys-title">
      <h2 id="keys-title" class="section-title">Keyboard</h2>
      <form
        class="type-row"
        onSubmit={e => {
          e.preventDefault()
          sendText()
          if (field.current) field.current.focus()
        }}
      >
        <input
          ref={field} type="text" class="text-field" value={text.v} placeholder="Type here, then send"
          aria-label="Text to type on the computer" autocomplete="off" autocapitalize="off" spellcheck={false}
          enterkeyhint="send" maxLength={8000}
          onInput={e => text.set(e.currentTarget.value)}
        />
        <Button type="submit" class="primary" disabled={!text.v}>Send</Button>
      </form>

      <div class="mod-row" role="group" aria-label="Hold down for the next key">
        {MODIFIERS.map(m => (
          <button
            key={m} type="button" class={`key mod ${mods.v.indexOf(m) >= 0 ? 'toggle-on' : ''}`} aria-pressed={mods.v.indexOf(m) >= 0}
            onClick={() => toggle(m)}
          >
            {modifierLabel(m, p.platform)}
          </button>
        ))}
      </div>

      <div class="key-grid">
        {EDIT_KEYS.map(k => <KeyButton key={k} name={k} onPress={press} />)}
      </div>

      <div class="key-cluster">
        <div class="arrows" role="group" aria-label="Arrow keys">
          <span />
          <IconButton icon="up" label="Up" class="key" onClick={() => press('ArrowUp')} />
          <span />
          <IconButton icon="left" label="Left" class="key" onClick={() => press('ArrowLeft')} />
          <IconButton icon="down" label="Down" class="key" onClick={() => press('ArrowDown')} />
          <IconButton icon="right" label="Right" class="key" onClick={() => press('ArrowRight')} />
        </div>
        <div class="nav-keys">
          {NAV_KEYS.map(k => <KeyButton key={k} name={k} onPress={press} />)}
        </div>
      </div>

      <h3 class="sub-head">Media and more</h3>
      <div class="key-grid">
        {MEDIA_KEYS.map(m => <IconButton key={m.key} icon={m.icon} label={KEY_LABEL[m.key]} class="key" onClick={() => press(m.key)} />)}
        {VOLUME_KEYS.map(k => <KeyButton key={k} name={k} onPress={press} />)}
      </div>
      <div class="key-grid wide">
        {FUNCTION_KEYS.map(k => <KeyButton key={k} name={k} onPress={press} />)}
      </div>
      <p class="hint"><Icon name="info" size={16} /><span>Keys go to the window that is in front on the computer.</span></p>
    </section>
  )
}

function KeyButton(p: { name: RemoteKey; onPress(key: RemoteKey): void }): JSX.Element {
  return (
    <button type="button" class="key" onClick={() => p.onPress(p.name)}>
      {KEY_LABEL[p.name]}
    </button>
  )
}
