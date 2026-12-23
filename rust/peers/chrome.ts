/**
 * A real Chrome or Chromium on the pages of Farscreen, driven over its DevTools protocol. Without a
 * window, so nobody sees or hears it.
 *
 * `node chrome.ts --out <folder> --connect <port of Farscreen>`
 *     The receiver page. Every picture of a live session is read as `inspect.ts` does it.
 * `node chrome.ts --out <folder> --remote <address with key>`
 *     The phone remote. Lines on stdin: `{"tap": <label of a button>}`, `{"drag": [dx, dy]}` on the
 *     trackpad, `{"type": <text>}` into the field for text. Each is answered by the event `done`.
 *
 * The browser is `CHROME`, or the first one of the usual names in the path.
 */
import { spawn, spawnSync } from 'node:child_process'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { HOST, finish, option, outFolder, say, stdinEnds } from './common.ts'

const out = outFolder()
const remote = option('remote')
const NAMES = [process.env.CHROME, 'google-chrome', 'google-chrome-stable', 'chromium', 'chromium-browser', 'chrome'].filter(Boolean) as string[]
const program = NAMES.find(name => spawnSync(name, ['--version'], { stdio: 'ignore' }).status === 0)
if (!program) throw new Error(`no browser: none of ${NAMES.join(', ')} runs`)

const browser = spawn(program, [
  '--headless=new', '--no-sandbox', '--no-first-run', '--mute-audio', '--autoplay-policy=no-user-gesture-required', '--disable-extensions',
  // Nothing of its own over the network, and no question to the keyring of the desktop.
  '--disable-component-update', '--disable-background-networking', '--password-store=basic', '--disable-dev-shm-usage',
  '--remote-debugging-port=0', `--user-data-dir=${join(out, 'profile')}`, 'about:blank',
], { stdio: ['ignore', 'ignore', 'pipe'] })
const address = await new Promise<string>((resolve, reject) => {
  let said = ''
  browser.stderr.on('data', d => {
    said += String(d)
    const found = /DevTools listening on (ws:\S+)/.exec(said)
    if (found) resolve(found[1]!)
  })
  browser.once('exit', () => reject(new Error(`${program} ended: ${said}`)))
})

const errors: string[] = []
const socket = new WebSocket(address)
await new Promise(r => (socket.onopen = r))
const waiting = new Map<number, (answer: any) => void>()
let calls = 0
let session: string | undefined
socket.onmessage = event => {
  const m = JSON.parse(String(event.data))
  if (m.id) waiting.get(m.id)?.(m)
  else if (m.method === 'Runtime.exceptionThrown') errors.push(m.params.exceptionDetails.exception?.description ?? m.params.exceptionDetails.text)
  else if (m.method === 'Log.entryAdded' && m.params.entry.level === 'error') errors.push(`${m.params.entry.text} ${m.params.entry.url ?? ''}`)
}
const call = (method: string, params: Record<string, unknown> = {}): Promise<any> =>
  new Promise((resolve, reject) => {
    const id = ++calls
    waiting.set(id, answer => {
      waiting.delete(id)
      if (answer.error) reject(new Error(`${method}: ${answer.error.message}`))
      else resolve(answer.result)
    })
    socket.send(JSON.stringify({ id, method, params, sessionId: session }))
  })
/** The value of an expression in the page. */
async function ask(expression: string): Promise<any> {
  const { result, exceptionDetails } = await call('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true })
  if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text)
  return result.value
}
const pause = (ms: number): Promise<void> => new Promise(r => setTimeout(r, ms))
async function until(what: string, expression: string): Promise<any> {
  const end = Date.now() + 15000
  for (;;) {
    const value = await ask(expression)
    if (value) return value
    if (Date.now() > end) throw new Error(`${what} is not there`)
    await pause(50)
  }
}

const { targetId } = await call('Target.createTarget', { url: 'about:blank' })
session = (await call('Target.attachToTarget', { targetId, flatten: true })).sessionId
await call('Runtime.enable')
await call('Log.enable')
await call('Page.enable')

/** Runs in the receiver page: reads the counter of the test window and listens to the sound. */
function meter(): void {
  const video = document.getElementById('video') as HTMLVideoElement
  const strip = document.createElement('canvas')
  const paint = strip.getContext('2d', { willReadFrequently: true })!
  const seen = { pictures: 0, readable: 0, distinct: 0, backwards: 0, width: 0, height: 0, peak: 0, hz: 0 }
  let last = -1
  const each = (): void => {
    video.requestVideoFrameCallback(each)
    const { videoWidth: w, videoHeight: h } = video
    if (!video.srcObject || !w) return
    Object.assign(seen, { width: w, height: h })
    seen.pictures++
    strip.width = w
    strip.height = 1
    // The middle line of the strip, see src/bin/window.rs.
    paint.drawImage(video, 0, Math.floor(h / 36), w, 1, 0, 0, w, 1)
    const line = paint.getImageData(0, 0, w, 1).data
    let bits = 0
    for (let i = 0; i < 32; i++) bits = bits * 2 + (line[Math.floor(((i + 0.5) * w) / 32) * 4]! > 128 ? 1 : 0)
    const count = Math.floor(bits / 65536)
    if ((count ^ (bits % 65536)) !== 65535) return
    seen.readable++
    if (count < last) seen.backwards++
    if (count !== last) seen.distinct++
    last = count
  }
  video.requestVideoFrameCallback(each)
  const context = new AudioContext()
  const ear = context.createAnalyser()
  ear.fftSize = 32768
  let heard: MediaStream | null = null
  const wave = new Float32Array(ear.fftSize)
  const tones = new Float32Array(ear.frequencyBinCount)
  setInterval(() => {
    const stream = video.srcObject as MediaStream | null
    if (!stream?.getAudioTracks().length) return
    if (stream !== heard) context.createMediaStreamSource((heard = stream)).connect(ear)
    ear.getFloatTimeDomainData(wave)
    const peak = wave.reduce((a, b) => Math.max(a, Math.abs(b)), 0)
    if (peak < seen.peak) return
    ear.getFloatFrequencyData(tones)
    seen.peak = peak
    seen.hz = (tones.indexOf(tones.reduce((a, b) => Math.max(a, b))) * context.sampleRate) / ear.fftSize
  }, 200)
  Object.assign(window, { seen })
}

/** Where the middle of an element is. */
const place = (what: string, element: string): Promise<{ x: number; y: number }> =>
  until(what, `(() => { const e = ${element}; if (!e || e.disabled) return null; e.scrollIntoView({ block: 'center' }); const r = e.getBoundingClientRect(); return { x: r.x + r.width / 2, y: r.y + r.height / 2 } })()`)
const touch = (type: string, points: Array<{ x: number; y: number }>): Promise<unknown> => call('Input.dispatchTouchEvent', { type, touchPoints: points })
async function tap(at: { x: number; y: number }): Promise<void> {
  await touch('touchStart', [at])
  await touch('touchEnd', [])
}
async function obey(order: any): Promise<void> {
  if (order.tap) {
    const label = JSON.stringify(order.tap)
    await tap(await place(order.tap, `[...document.querySelectorAll('button')].find(b => b.textContent.trim() === ${label} || b.ariaLabel === ${label})`))
  } else if (order.type !== undefined) {
    await tap(await place('the field', `document.querySelector('.text-field')`))
    await call('Input.insertText', { text: order.type })
  } else if (order.drag) {
    const at = await place('the trackpad', `document.querySelector('.trackpad')`)
    const [dx, dy] = order.drag
    await touch('touchStart', [at])
    for (let i = 1; i <= 10; i++) {
      await touch('touchMove', [{ x: at.x + (dx * i) / 10, y: at.y + (dy * i) / 10 }])
      await pause(16)
    }
    await touch('touchEnd', [])
  }
}

if (remote) {
  await call('Emulation.setDeviceMetricsOverride', { width: 390, height: 844, deviceScaleFactor: 1, mobile: true })
  await call('Emulation.setTouchEmulationEnabled', { enabled: true })
  await call('Page.navigate', { url: remote })
  await until('the remote', `document.querySelector('nav.tabs')`)
  createInterface({ input: process.stdin }).on('line', line => {
    obey(JSON.parse(line)).then(() => say('done', { order: line }), error => say('failed', { order: line, error: String(error) }))
  })
} else {
  await call('Page.navigate', { url: `http://${HOST}:${option('connect')}/` })
  await until('the connection', `document.body?.classList.contains('online')`)
  await ask(`(${meter})()`)
}
say('listening')

await stdinEnds()
const summary = remote
  ? { text: await ask('document.body.innerText'), pictures: await ask(`[...document.images].map(i => i.naturalWidth)`) }
  : await ask('seen')
await call('Browser.close').catch(() => undefined)
await new Promise(r => (browser.exitCode === null ? browser.once('exit', r) : r(null)))
finish({ errors, browser: program, ...summary })
