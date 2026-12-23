/**
 * Receiver page: what a TV, tablet or second computer shows after opening our address.
 *
 * At any time the page shows exactly one thing: the waiting screen, a live stream (LivePlayer) or
 * a file (FilePlayer). Both use the same <video>, because TVs often have a single decoder and
 * browsers remember per element that the person allowed sound.
 */
import { WEB_PROTOCOL_VERSION } from '../../shared/web.ts'
import type { ServerToReceiver } from '../../shared/web.ts'
import { BYE_DUPLICATE, BYE_RELOAD } from './bye.ts'
import {
  WakeLock, canFullscreen, deviceId, enterFullscreen, guessName, isFullscreen, leaveFullscreen, quiet, readCaps, recall, recallForTab,
  remember, rememberForTab,
} from './device.ts'
import { FilePlayer } from './files.ts'
import { LivePlayer } from './live.ts'
import { Link } from './socket.ts'

const $ = <T extends Element>(id: string): T => document.getElementById(id) as unknown as T

const video = $<HTMLVideoElement>('video')
const image = $<HTMLImageElement>('image')
const startButton = $<HTMLButtonElement>('start')
const unmuteButton = $<HTMLButtonElement>('unmute')
const nameForm = $<HTMLFormElement>('name-form')
const nameInput = $<HTMLInputElement>('name-input')
const barPlay = $<HTMLButtonElement>('bar-play')
const barSound = $<HTMLButtonElement>('bar-sound')
const barFull = $<HTMLButtonElement>('bar-full')

/** How long the buttons stay after the last key press. */
const BAR_MS = 5000
/** A live picture may miss the control connection for this long before the page gives up on it. */
const OFFLINE_LIMIT_MS = 20_000

const id = deviceId()
const caps = readCaps(video)
const wakeLock = new WakeLock()

let name = recall('name') || guessName(navigator.userAgent)
let hostName = recall('host') || ''
let online = false
let duplicate = false
let live: LivePlayer | null = null
let file: FilePlayer | null = null
let senderPaused = false
/** Volume and mute as set by the computer or the person. */
let level = Math.min(1, Math.max(0, Number(recallForTab('level') || 1)))
let muted = recallForTab('muted') === '1'
/** Last volume message, to avoid repeating it. */
let reported = ''
/** The browser only lets us play silently until somebody presses a button. */
let forcedMute = false
/** Not even silent playback was allowed. */
let blocked = false
/** Somebody pressed a button on this page since it was opened. */
let activated = false

let barTimer = 0
let offlineTimer = 0
let troubleTimer = 0
let toastText = ''
/** A live picture has started, and for a while nothing of it came. */
let opening = false
let openingTimer = 0

// ---- connection ---------------------------------------------------------------------------------

const link = new Link({
  hello: () => ({
    t: 'hello', role: 'receiver', v: WEB_PROTOCOL_VERSION, deviceId: id, name, userAgent: navigator.userAgent.slice(0, 400), caps,
  }),
  message: receive,
  down() {
    online = false
    if ((live || file) && !offlineTimer) {
      offlineTimer = window.setTimeout(() => {
        offlineTimer = 0
        const running = live ? live.state === 'connected' : file !== null && file.state === 'playing'
        if (!online && !running) showNothing()
      }, OFFLINE_LIMIT_MS)
    }
    render()
  },
})

function receive(m: ServerToReceiver): void {
  switch (m.t) {
    case 'welcome':
      online = true
      duplicate = false
      window.clearTimeout(offlineTimer)
      offlineTimer = 0
      hostName = m.hostName
      remember('host', hostName)
      reported = ''
      sendVolume()
      // What is still running tells the computer that this page was not reloaded.
      if (live) link.send({ t: 'rtc.state', sessionId: live.sessionId, state: live.state })
      if (file) file.report()
      break
    case 'idle':
      showNothing()
      break
    case 'rtc.start':
      startLive(m.sessionId, m.audio, m.video)
      break
    case 'rtc.signal':
      if (live && live.sessionId === m.sessionId) live.signal(m.signal)
      return
    case 'rtc.stop':
      if (live && live.sessionId === m.sessionId) showNothing()
      break
    case 'paused':
      if (live && live.sessionId === m.sessionId) senderPaused = m.paused
      break
    case 'media.load':
      startFile(m)
      break
    case 'media.play':
      if (file && file.load.sessionId === m.sessionId) file.play()
      return
    case 'media.pause':
      if (file && file.load.sessionId === m.sessionId) file.pause()
      return
    case 'media.seek':
      if (file && file.load.sessionId === m.sessionId) file.seek(m.positionSec)
      return
    case 'media.subtitle':
      if (file && file.load.sessionId === m.sessionId) file.subtitle(m.index)
      return
    case 'media.stop':
      if (file && file.load.sessionId === m.sessionId) showNothing()
      break
    case 'volume':
      level = m.level
      // While the browser forces silence, 'muted' is only an echo of what we reported.
      if (!forcedMute || !m.muted) muted = m.muted
      reported = JSON.stringify([m.level, m.muted])
      applyVolume()
      sendVolume() // says so when the computer asked for sound the browser still refuses
      break
    case 'bye':
      if (m.reason === BYE_RELOAD) return reloadOnce()
      if (m.reason === BYE_DUPLICATE) {
        duplicate = true
        link.backOff(10_000)
      }
      break
    default:
      return // newer server: ignore what we do not know
  }
  render()
}

function reloadOnce(): void {
  const last = Number(recall('reloaded') || 0)
  if (Date.now() - last < 60_000) return
  remember('reloaded', String(Date.now()))
  location.reload()
}

// ---- content ------------------------------------------------------------------------------------

/** Takes down whatever is on screen without changing the view yet. */
function clear(): void {
  window.clearTimeout(troubleTimer)
  window.clearTimeout(openingTimer)
  opening = false
  toastText = ''
  senderPaused = false
  forcedMute = false
  blocked = false
  if (live) {
    live.close()
    live = null
    video.srcObject = null
  }
  if (file) {
    file.close()
    file = null
  }
}

function showNothing(): void {
  if (!live && !file) return
  clear()
  hideBar()
  render()
  focusFirst()
}

function startLive(sessionId: string, audio: boolean, hasVideo: boolean): void {
  clear()
  video.removeAttribute('crossorigin')
  try {
    live = new LivePlayer(sessionId, { audio, video: hasVideo }, {
      signal: signal => link.send({ t: 'rtc.signal', sessionId, signal }),
      state(state) {
        link.send({ t: 'rtc.state', sessionId, state })
        window.clearTimeout(troubleTimer)
        if (state === 'connected') toastText = ''
        else if (state !== 'connecting') {
          // Short drop-outs heal by themselves; do not alarm anybody before that.
          troubleTimer = window.setTimeout(() => {
            toastText = 'The picture stopped. Reconnecting.'
            render()
          }, 1500)
        }
        render()
      },
      stream(stream) {
        if (video.srcObject !== stream) video.srcObject = stream
        tryPlay()
      },
    })
    link.send({ t: 'rtc.state', sessionId, state: 'connecting' })
    // The computer may first ask somebody what to share.
    if (hasVideo) {
      openingTimer = window.setTimeout(() => {
        opening = true
        render()
      }, 1500)
    }
  } catch {
    link.send({ t: 'rtc.state', sessionId, state: 'failed' })
  }
  afterStart()
}

function startFile(m: Extract<ServerToReceiver, { t: 'media.load' }>): void {
  clear()
  file = new FilePlayer(m, video, image, {
    state(state, positionSec, durationSec, error) {
      link.send({
        t: 'media.state', sessionId: m.sessionId, state, positionSec, durationSec, ...(error === undefined ? {} : { error }),
      })
      render()
    },
    play: tryPlay,
  })
  afterStart()
}

function afterStart(): void {
  applyVolume()
  closeNameForm()
  if (document.activeElement instanceof HTMLElement) document.activeElement.blur()
  render()
}

/** Starts the <video>; falls back to silent playback where sound needs a button press first. */
function tryPlay(): void {
  const attempt = video.play()
  if (!attempt || typeof attempt.then !== 'function') return
  attempt.then(
    () => {
      blocked = false
      sendVolume()
      render()
    },
    (err: unknown) => {
      if (!live && !file) return
      if ((err as { name?: string })?.name !== 'NotAllowedError') return // replaced or stopped meanwhile
      if (!video.muted) {
        forcedMute = true
        applyVolume()
        sendVolume()
        tryPlay()
      } else {
        blocked = true
      }
      render()
    },
  )
}

function applyVolume(): void {
  rememberForTab('level', String(level))
  rememberForTab('muted', muted ? '1' : '0')
  video.muted = muted || forcedMute
  try {
    video.volume = level
  } catch {
    // volume is fixed on some devices
  }
}

function sendVolume(): void {
  const now = JSON.stringify([level, muted || forcedMute])
  if (now === reported) return
  reported = now
  link.send({ t: 'volume', level, muted: muted || forcedMute })
}

/** Any button press on this page counts as permission for sound. */
function allowSound(): void {
  activated = true
  if (!forcedMute && !blocked) return
  forcedMute = false
  blocked = false
  applyVolume()
  sendVolume()
  tryPlay()
}

// ---- view ---------------------------------------------------------------------------------------

function text(elementId: string, value: string): void {
  const el = $<HTMLElement>(elementId)
  if (el.textContent !== value) el.textContent = value
}

function render(): void {
  const c = document.body.classList
  const set = (cls: string, on: boolean): void => (on ? c.add(cls) : c.remove(cls))
  const kind = live ? (live.hasVideo ? 'video' : 'sound') : file ? (file.load.kind === 'audio' ? 'sound' : file.load.kind) : 'wait'
  set('show-wait', kind === 'wait')
  set('show-video', kind === 'video')
  set('show-image', kind === 'image')
  set('show-sound', kind === 'sound')
  set('online', online)

  const computer = hostName || 'the computer'
  if (duplicate) {
    text('headline', 'Already open here')
    text('hint', 'This screen is open in another tab or window. Close that one to use this page.')
  } else if (online) {
    text('headline', `Ready for ${computer}`)
    text('hint', `On ${computer}, choose “${name}” in Farscreen. It will appear here.`)
  } else {
    text('headline', `Looking for ${computer}`)
    text('hint', 'Check that Farscreen is running there and that this device is on the same network.')
  }
  text('name', name)
  text('status-text', duplicate ? 'Open in another tab' : online ? `Connected to ${computer}` : 'Connecting')
  startButton.textContent = activated ? 'Full screen' : canFullscreen() ? 'Turn on sound and full screen' : 'Turn on sound'
  startButton.hidden = activated && (isFullscreen() || !canFullscreen())

  const playing = live ? live.state === 'connected' && !senderPaused : !!file && file.state === 'playing'
  set('is-playing', playing)
  set('is-paused', live ? senderPaused : !!file && file.state === 'paused' && !blocked)
  const audible = live ? live.hasAudio : !!file && file.load.kind !== 'image'
  set('needs-sound', (blocked || (forcedMute && audible)) && kind !== 'wait')
  unmuteButton.textContent = blocked ? 'Press to start' : 'Turn on sound'
  text('sound-title', file ? file.load.title : live ? `Sound from ${computer}` : '')

  if (video.readyState >= 2) opening = false
  const toast = toastText || (!online && kind !== 'wait' ? `Connection to ${computer} lost. Reconnecting.` : opening ? `Waiting for the picture from ${computer}.` : '')
  set('has-toast', toast !== '')
  text('toast', toast)

  text('bar-title', file ? file.load.title : live ? `Live from ${computer}` : '')
  barPlay.hidden = !file || file.load.kind === 'image'
  barPlay.textContent = file && (file.state === 'playing' || file.state === 'buffering') ? 'Pause' : 'Play'
  barSound.hidden = !audible
  barSound.textContent = video.muted ? 'Turn on sound' : 'Turn off sound'
  barFull.hidden = !canFullscreen()
  barFull.textContent = isFullscreen() ? 'Leave full screen' : 'Full screen'

  wakeLock.want(kind !== 'wait')
  if (c.contains('needs-sound') && !c.contains('has-bar') && document.activeElement !== unmuteButton) unmuteButton.focus()
}

function showBar(focus: boolean): void {
  if (!live && !file) return
  const shown = document.body.classList.contains('has-bar')
  document.body.classList.add('has-bar')
  document.body.classList.remove('idle-cursor')
  window.clearTimeout(barTimer)
  barTimer = window.setTimeout(hideBar, BAR_MS)
  if (!shown) {
    render()
    if (focus) focusFirst()
  }
}

function hideBar(): void {
  window.clearTimeout(barTimer)
  document.body.classList.remove('has-bar')
  if (live || file) document.body.classList.add('idle-cursor')
  else document.body.classList.remove('idle-cursor')
  const active = document.activeElement
  if (active instanceof HTMLElement && $('bar').contains(active)) active.blur()
  render()
}

// ---- name ----------------------------------------------------------------------------------------

function openNameForm(): void {
  $<HTMLElement>('name-view').hidden = true
  nameForm.hidden = false
  nameInput.value = name
  nameInput.focus()
  nameInput.select()
}

function closeNameForm(): void {
  if (nameForm.hidden) return
  nameForm.hidden = true
  $<HTMLElement>('name-view').hidden = false
  $<HTMLButtonElement>('rename').focus()
}

nameForm.addEventListener('submit', e => {
  e.preventDefault()
  const next = nameInput.value.replace(/\s+/g, ' ').trim().slice(0, 48)
  if (next && next !== name) {
    name = next
    remember('name', name)
    link.send({ t: 'rename', name })
  }
  closeNameForm()
  render()
})
$('rename').addEventListener('click', openNameForm)
$('name-cancel').addEventListener('click', closeNameForm)

// ---- buttons -------------------------------------------------------------------------------------

startButton.addEventListener('click', () => {
  // Playing the (empty) element now is what allows sound later on Safari and older TVs.
  applyVolume()
  if (!live && !file) quiet(video.play())
  allowSound()
  enterFullscreen()
  render()
  focusFirst()
})
unmuteButton.addEventListener('click', () => {
  muted = false
  allowSound()
  enterFullscreen()
  unmuteButton.blur()
  render()
})
barPlay.addEventListener('click', () => {
  if (file) togglePlay()
})
barSound.addEventListener('click', () => {
  if (video.muted) {
    muted = false
    allowSound()
  } else {
    muted = true
  }
  applyVolume()
  sendVolume()
  render()
})
barFull.addEventListener('click', () => (isFullscreen() ? leaveFullscreen() : enterFullscreen()))
$('bar-stop').addEventListener('click', leave)

function togglePlay(): void {
  if (!file) return
  if (file.state === 'playing' || file.state === 'buffering') file.pause()
  else file.play()
}

function leave(): void {
  const sessionId = live ? live.sessionId : file ? file.load.sessionId : null
  if (sessionId === null) return
  link.send({ t: 'leave', sessionId })
  showNothing()
}

// ---- keys, pointer ---------------------------------------------------------------------------------

/** Buttons and fields that can be reached right now, in reading order. */
function reachable(): HTMLElement[] {
  const all = document.querySelectorAll<HTMLElement>('button, input')
  return Array.prototype.filter.call(all, (el: HTMLElement) => el.offsetWidth > 0) as HTMLElement[]
}

function focusFirst(): void {
  const first = reachable()[0]
  if (first) first.focus()
}

/** Moves the focus for the arrow keys: to the nearest element in that direction. */
function move(dx: number, dy: number): boolean {
  const items = reachable()
  const from = document.activeElement as HTMLElement
  if (items.indexOf(from) < 0) {
    focusFirst()
    return items.length > 0
  }
  const a = from.getBoundingClientRect()
  let best: HTMLElement | null = null
  let bestScore = Infinity
  for (const el of items) {
    if (el === from) continue
    const b = el.getBoundingClientRect()
    const x = b.left + b.width / 2 - (a.left + a.width / 2)
    const y = b.top + b.height / 2 - (a.top + a.height / 2)
    const along = dx ? x * dx : y * dy
    const across = Math.abs(dx ? y : x)
    const sameRow = Math.abs(y) < a.height / 2
    if (along <= 1 || (dx !== 0 && !sameRow) || (dy !== 0 && sameRow)) continue
    const score = along + across * 0.3
    if (score < bestScore) {
      bestScore = score
      best = el
    }
  }
  if (best) best.focus()
  return best !== null
}

type Action = 'left' | 'right' | 'up' | 'down' | 'ok' | 'back' | 'play' | 'pause' | 'toggle' | 'stop' | null

/** Remote controls report some keys by number only (LG 461, Samsung 10009/10252 …). */
function actionOf(e: KeyboardEvent): Action {
  switch (e.keyCode) {
    case 37: return 'left'
    case 38: return 'up'
    case 39: return 'right'
    case 40: return 'down'
    case 13: return 'ok'
    case 27: case 461: case 10009: return 'back'
    case 415: return 'play'
    case 19: return 'pause'
    case 179: case 10252: return 'toggle'
    case 413: case 178: return 'stop'
  }
  switch (e.key) {
    case 'GoBack': case 'BrowserBack': return 'back'
    case 'MediaPlayPause': return 'toggle'
    case 'MediaPlay': return 'play'
    case 'MediaPause': return 'pause'
    case 'MediaStop': return 'stop'
    case ' ': case 'Spacebar': return 'ok'
  }
  return null
}

document.addEventListener('keydown', e => {
  if (e.ctrlKey || e.altKey || e.metaKey) return
  const action = actionOf(e)
  if (!action) return
  if (document.activeElement === nameInput) {
    if (action === 'back') {
      e.preventDefault()
      closeNameForm()
    } else if (action === 'up' || action === 'down') {
      e.preventDefault()
      move(0, action === 'up' ? -1 : 1)
    }
    return
  }
  const showing = live !== null || file !== null
  const bar = document.body.classList.contains('has-bar')
  switch (action) {
    case 'ok':
      if (document.activeElement instanceof HTMLButtonElement && document.activeElement.offsetWidth > 0) {
        if (bar) showBar(false)
        return // the browser turns it into a click
      }
      e.preventDefault()
      allowSound()
      if (showing) showBar(true)
      else focusFirst()
      return
    case 'back':
      // On the waiting screen Back keeps its normal meaning: leave the page.
      if (!showing && nameForm.hidden) return
      e.preventDefault()
      if (!showing) closeNameForm()
      else if (bar) hideBar()
      else {
        showBar(false)
        $<HTMLButtonElement>('bar-stop').focus()
      }
      return
    case 'play':
      if (file) file.play()
      return
    case 'pause':
      if (file) file.pause()
      return
    case 'toggle':
      togglePlay()
      return
    case 'stop':
      leave()
      return
  }
  e.preventDefault()
  if (showing && !bar) {
    if (file && file.seekable && (action === 'left' || action === 'right')) {
      file.seek(video.currentTime + (action === 'left' ? -10 : 10))
      showBar(false)
      barPlay.focus()
    } else {
      showBar(true)
    }
    return
  }
  if (bar) showBar(false)
  move(action === 'left' ? -1 : action === 'right' ? 1 : 0, action === 'up' ? -1 : action === 'down' ? 1 : 0)
})

let pointerAt = ''
document.addEventListener('mousemove', e => {
  // Some TVs send mousemove without movement when the picture changes.
  const at = `${e.screenX},${e.screenY}`
  if (at === pointerAt) return
  pointerAt = at
  showBar(false)
})
$('stage').addEventListener('click', () => {
  allowSound()
  if (document.body.classList.contains('has-bar') && 'ontouchstart' in window) hideBar()
  else showBar(false)
  render()
})
$('stage').addEventListener('dblclick', () => (isFullscreen() ? leaveFullscreen() : enterFullscreen()))
video.addEventListener('loadeddata', render)
for (const event of ['fullscreenchange', 'webkitfullscreenchange']) document.addEventListener(event, render)

render()
focusFirst()
link.connect()
