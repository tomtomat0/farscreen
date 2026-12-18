/**
 * Runs the real engine client, sources service and capture page against this computer's screen and
 * sound. Started by run.mjs; prints one line per check and exits with 1 when any of them failed.
 */
import { BrowserWindow, app, ipcMain } from 'electron'
import { createServer } from 'node:http'
import { join } from 'node:path'
import { AppCommandBus } from '../../../src/main/core/command-bus.ts'
import { createLogger } from '../../../src/main/core/log.ts'
import { NoticeBoard } from '../../../src/main/core/notices.ts'
import { AppStateHub } from '../../../src/main/core/state-hub.ts'
import type { PipelineHandle, PlatformService } from '../../../src/main/core/types.ts'
import type { BaseDeps } from '../../../src/main/core/wiring.ts'
import { createEngineClient } from '../../../src/main/engine/index.ts'
import { createSourcesService } from '../../../src/main/engine/sources.ts'
import type {
  AudioParams, EngineInput, EngineOutput, PcmBlockMeta, PipelineSpec, PlayerState, RecorderChunkMeta, VideoParams,
} from '../../../src/shared/engine.ts'
import { DEFAULT_SETTINGS } from '../../../src/shared/model.ts'

const dist = process.env['FARSCREEN_HARNESS']!
const only = process.env['FARSCREEN_ONLY'] ?? ''
const log = createLogger({ level: process.env['FARSCREEN_VERBOSE'] ? 'debug' : 'warn' })
const sleep = (ms: number): Promise<void> => new Promise(resolve => setTimeout(resolve, ms))

let failures = 0
function check(name: string, ok: boolean, measured?: unknown): void {
  if (!ok) failures++
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${name}${measured === undefined ? '' : `  ${JSON.stringify(measured)}`}`)
}

async function until(test: () => boolean, ms: number): Promise<boolean> {
  const end = Date.now() + ms
  while (!test()) {
    if (Date.now() > end) return false
    await sleep(20)
  }
  return true
}

const VIDEO: VideoParams = {
  maxWidth: 1920, maxHeight: 1080, maxFps: 30, bitrateKbps: 4500, hint: 'detail', underscanPercent: 0,
}
const AUDIO: AudioParams = { bitrateKbps: 128, muteLocal: false }
const MP4: EngineOutput = {
  kind: 'recorder', container: 'mp4', videoCodec: 'h264', audioCodec: 'aac', timesliceMs: 250, keyFrameIntervalMs: 1000,
}
const WEBM: EngineOutput = { ...MP4, container: 'webm', videoCodec: 'vp8', audioCodec: 'opus' }
const PCM: EngineOutput = { kind: 'pcm', sampleRate: 44100, blockFrames: 352 }

interface Chunk {
  meta: RecorderChunkMeta
  data: Buffer
  at: number
}

function record(handle: PipelineHandle): { chunks: Chunk[]; of(generation: number): Chunk[]; bytes(generation: number): Buffer } {
  const chunks: Chunk[] = []
  handle.on('chunk', (meta, data) => chunks.push({ meta, data, at: Date.now() }))
  const of = (generation: number): Chunk[] => chunks.filter(c => c.meta.generation === generation)
  return { chunks, of, bytes: generation => Buffer.concat(of(generation).map(c => c.data)) }
}

const wellFormed = (chunks: Chunk[]): boolean =>
  chunks.length > 0 && chunks.every((c, i) => c.meta.seq === i && c.meta.init === (i === 0))
const isMp4Init = (data: Buffer): boolean => data.toString('latin1', 4, 8) === 'ftyp' && data.includes('moov')
const isWebmInit = (data: Buffer): boolean => data.readUInt32BE(0) === 0x1a45dfa3

/** Every top-level MP4 box of a buffer, to show that chunks are cut at box borders. */
function boxes(data: Buffer): string[] | null {
  const out: string[] = []
  let at = 0
  while (at < data.length) {
    if (at + 8 > data.length) return null
    const size = data.readUInt32BE(at)
    if (size < 8 || at + size > data.length) return null
    out.push(data.toString('latin1', at + 4, at + 8))
    at += size
  }
  return out
}

async function main(): Promise<void> {
  const settings = { ...DEFAULT_SETTINGS }
  const state = new AppStateHub()
  const deps = {
    app: { version: '0', platform: 'win32', rootDir: dist, distDir: dist, userDataDir: dist, dev: true, deviceName: () => 'Harness' },
    log,
    store: { settings },
    state,
    bus: new AppCommandBus(log, () => settings),
    notices: new NoticeBoard(() => undefined),
  } as unknown as BaseDeps
  const engine = createEngineClient(deps)
  const sources = createSourcesService({ ...deps, platform: { isVirtualMonitorName: () => false } as unknown as PlatformService })

  const target = new BrowserWindow({
    width: 641, height: 433, x: 60, y: 60, useContentSize: true, frame: false, show: false, alwaysOnTop: true, title: 'Harness target',
    webPreferences: { backgroundThrottling: false, autoplayPolicy: 'no-user-gesture-required' },
  })
  await target.loadFile(join(dist, 'pages/target.html'))
  target.showInactive()
  const viewer = new BrowserWindow({
    show: false, width: 800, height: 600,
    webPreferences: { backgroundThrottling: false, nodeIntegration: true, contextIsolation: false, autoplayPolicy: 'no-user-gesture-required' },
  })
  viewer.webContents.on('console-message', e => e.level === 'error' && console.log('[viewer]', e.message))
  await viewer.loadFile(join(dist, 'pages/viewer.html'))

  const inTarget = (code: string): Promise<any> => target.webContents.executeJavaScript(code)
  const inViewer = (code: string): Promise<any> => viewer.webContents.executeJavaScript(code)
  const inspect = async (data: Buffer, mime: string): Promise<any> => {
    ;(globalThis as any).__data = data
    return inViewer(`new Promise((ok, no) => { require('electron').ipcRenderer.invoke('data').then(d => inspect(d, ${JSON.stringify(mime)})).then(ok, e => ok({ error: String(e) })) })`)
  }
  ipcMain.handle('data', () => (globalThis as any).__data)

  const windowId = target.getMediaSourceId()
  const win: EngineInput = { kind: 'desktop', sourceId: windowId, audio: true }
  let display: EngineInput = { kind: 'desktop', sourceId: 'screen:0:0', audio: true }
  let displayAspect = 1.5
  const start = (input: EngineInput, output: EngineOutput, video: VideoParams | null = VIDEO, audio: AudioParams | null = AUDIO) =>
    engine.start({ id: '', input, video, audio, output } satisfies PipelineSpec)

  /** Connects a webrtc pipeline to the viewer window. */
  const view = async (handle: PipelineHandle): Promise<{ states: string[] }> => {
    const states: string[] = []
    await inViewer('rtcStart()')
    handle.on('rtcState', s => states.push(s))
    handle.on('rtcSignal', s => viewer.webContents.send('viewer:signal', s))
    ipcMain.removeAllListeners('viewer:signal')
    ipcMain.on('viewer:signal', (_e, s) => handle.sendRtcSignal(s))
    return { states }
  }

  const tests: Record<string, () => Promise<void>> = {
    async ready() {
      const t = Date.now()
      const caps = await engine.whenReady()
      check('engine ready', true, { ms: Date.now() - t, rtc: caps.rtcVideoCodecs, formats: caps.recorderFormats.length })
      check('H264 offered first', caps.rtcVideoCodecs[0] === 'H264')
    },

    async sources() {
      const t = Date.now()
      const list = await sources.refresh()
      const ms = Date.now() - t
      const displays = list.filter(s => s.kind === 'display')
      const first = displays[0]!
      display = { kind: 'desktop', sourceId: first.sourceId, audio: true }
      displayAspect = first.width! / first.height!
      check('sources listed', displays.length > 0 && first.primary === true, {
        ms, displays: displays.map(d => [d.name, d.width, d.height]), windows: list.length - displays.length,
      })
      check('own windows excluded', !list.some(s => s.sourceId.split(':')[1] === windowId.split(':')[1]))
      const jpeg = sources.getThumbnail(first.sourceId)
      check('thumbnail is a JPEG', jpeg !== null && jpeg.readUInt16BE(0) === 0xffd8, jpeg?.length)
      const version = list.length
      await sources.refresh()
      check('second refresh works', sources.list().length > 0, version)
    },

    async mp4() {
      await inTarget('tone(true)')
      const t = Date.now()
      const handle = await start(display, MP4)
      const ms = Date.now() - t
      const rec = record(handle)
      const stats: unknown[] = []
      handle.on('stats', s => stats.push(s))
      await sleep(6000)
      handle.stop()
      const count = rec.chunks.length
      await sleep(300)
      check('mp4: nothing after stop', rec.chunks.length === count)
      check('mp4: started', /avc1/.test(handle.mimeType ?? ''), { ms, mime: handle.mimeType, size: [handle.width, handle.height] })
      check('mp4: aspect kept', Math.abs(handle.width! / handle.height! - displayAspect) < 0.01 && handle.height! <= 1080)
      check('mp4: chunk order and init', wellFormed(rec.chunks) && isMp4Init(rec.chunks[0]!.data), { chunks: count })
      check('mp4: box aligned', rec.chunks.slice(1).every(c => boxes(c.data)?.[0] === 'moof'), boxes(rec.chunks[1]!.data))
      const info = await inspect(rec.bytes(0), handle.mimeType!)
      check('mp4: plays', Math.abs(info.duration - 6.5) < 1.5 && info.width === handle.width, { duration: info.duration, size: [info.width, info.height] })
      const [l, r] = info.audio.tones ?? [[0, 0], [0, 0]]
      check('mp4: stereo sound', info.audio.channels === 2 && l[0] > 10 * l[1] && r[1] > 10 * r[0], info.audio)
      check('mp4: stats', stats.length >= 2, stats.at(-1))
      await inTarget('tone(false)')
    },

    async static() {
      await inTarget('setMoving(false); setColor("#285")')
      const handle = await start(win, WEBM)
      const rec = record(handle)
      await sleep(4000)
      handle.stop()
      const gaps = rec.chunks.slice(1).map((c, i) => c.at - rec.chunks[i]!.at)
      check('webm, static window: init', wellFormed(rec.chunks) && isWebmInit(rec.chunks[0]!.data), { chunks: rec.chunks.length, size: [handle.width, handle.height], mime: handle.mimeType })
      check('webm, static window: steady', rec.chunks.length > 8 && Math.max(...gaps) < 1500, { maxGapMs: Math.max(...gaps) })
      const info = await inspect(rec.bytes(0), handle.mimeType!)
      check('webm: plays, even size', info.width % 2 === 0 && info.height % 2 === 0 && Math.abs(info.duration - 4) < 1, { duration: info.duration, size: [info.width, info.height], centre: info.late?.centre })
      await inTarget('setMoving(true)')
    },

    async control() {
      await inTarget('setColor("#285")')
      const handle = await start(win, MP4, { ...VIDEO, underscanPercent: 10 })
      const rec = record(handle)
      const states: string[] = []
      handle.on('state', s => states.push(s))
      await sleep(1500)
      for (let i = 0; i < 3; i++) handle.restartRecorder()
      await until(() => rec.of(1).length > 2, 5000)
      check('restart: one new generation with init', wellFormed(rec.of(1)) && isMp4Init(rec.of(1)[0]!.data) && rec.of(2).length === 0)
      handle.setPaused(true)
      await sleep(400)
      await inTarget('setColor("#c00")')
      const before = rec.chunks.length
      await sleep(3000)
      check('pause: stream keeps flowing', rec.chunks.length - before >= 2, { chunks: rec.chunks.length - before })
      handle.restartRecorder()
      await until(() => rec.of(2).length > 1, 5000)
      const frozen = await inspect(rec.bytes(2), handle.mimeType!)
      check('pause: picture frozen', frozen.late.centre[1] > frozen.late.centre[0], frozen.late)
      check('underscan: border black', Math.max(...frozen.late.corner) < 20, frozen.late.corner)
      handle.setPaused(false)
      await sleep(300)
      handle.restartRecorder()
      await until(() => rec.of(3).length > 1, 5000)
      const live = await inspect(rec.bytes(3), handle.mimeType!)
      check('resume: picture live', live.late.centre[0] > live.late.centre[1], live.late)
      const t = Date.now()
      handle.update({ input: display, video: VIDEO })
      const switched = await until(() => rec.of(4).length > 1, 6000)
      const ms = (rec.of(4)[0]?.at ?? 0) - t
      const shown = await inspect(rec.bytes(4), handle.mimeType!)
      check('switch: new generation, new size', switched && wellFormed(rec.of(4)) && shown.width === handle.width && shown.width > 1000, { ms, size: [shown.width, shown.height], engine: [handle.width, handle.height] })
      handle.update({ input: { kind: 'audio' }, video: null })
      const audioOnly = await until(() => rec.of(5).length > 1, 6000)
      const black = audioOnly ? await inspect(rec.bytes(5), handle.mimeType!) : null
      check('switch to audio only: black picture', audioOnly && Math.max(...black.late.centre) < 20, { ...black, engine: [handle.width, handle.height], generations: rec.chunks.map(c => `${c.meta.generation}.${c.meta.seq}@${c.at - t}`) })
      check('states', JSON.stringify(states) === '["paused","running"]', states)
      handle.stop()
    },

    async resize() {
      const handle = await start(win, MP4)
      const rec = record(handle)
      const before = [handle.width, handle.height]
      target.setContentSize(1100, 433)
      const followed = await until(() => rec.of(1).length > 0, 7000)
      await sleep(100)
      check('window resize: recording follows', followed && handle.width! > before[0]! * 1.3, { before, after: [handle.width, handle.height] })
      handle.stop()
      target.setContentSize(641, 433)
      await sleep(300)
    },

    async webrtc() {
      await inTarget('tone(true); setColor("#285")')
      const handle = await start(win, { kind: 'webrtc' })
      const t = Date.now()
      const { states } = await view(handle)
      const connected = await until(() => states.includes('connected'), 8000)
      check('webrtc: connected', connected, { ms: Date.now() - t, states })
      await sleep(2500)
      const a = await inViewer('rtcStats()')
      await sleep(2000)
      const b = await inViewer('rtcStats()')
      check('webrtc: H264 video arrives', /H264/.test(b.video?.codec) && (b.video.frames - a.video.frames) / 2 > 24, { ...b.video, fps: (b.video.frames - a.video.frames) / 2 })
      const tones = await inViewer('rtcTones()')
      check('webrtc: stereo sound', tones[0][0] > 5 * tones[0][1] && tones[1][1] > 5 * tones[1][0], { codec: b.audio?.codec, tones })

      handle.setPaused(true)
      await sleep(500)
      await inTarget('setColor("#c00")')
      await sleep(1200)
      const c = await inViewer('rtcStats()')
      const frozen = await inViewer('pixel(0.5, 0.8)')
      await sleep(1000)
      const d = await inViewer('rtcStats()')
      const quiet = await inViewer('rtcTones()')
      check('webrtc pause: frozen, alive, silent', frozen[1] > frozen[0] && d.video.frames > c.video.frames && quiet[0][0] < tones[0][0] / 50, { frozen, frames: d.video.frames - c.video.frames, quiet: quiet[0][0] })
      handle.setPaused(false)
      await sleep(700)
      const live = await inViewer('pixel(0.5, 0.8)')
      check('webrtc resume', live[0] > live[1], live)

      handle.update({ input: display })
      await sleep(2500)
      const e = await inViewer('rtcStats()')
      check('webrtc switch to display', e.video.width > 1000 && e.video.height <= 1080 && Math.abs(e.video.width / e.video.height - displayAspect) < 0.02, e.video)
      handle.update({ input: win, video: { ...VIDEO, underscanPercent: 10 } })
      await sleep(1500)
      const corner = await inViewer('pixel(0, 0)')
      const centre = await inViewer('pixel(0.5, 0.8)')
      check('webrtc underscan', Math.max(...corner) < 30 && centre[0] > 100, { corner, centre })
      const stats: unknown[] = []
      handle.on('stats', s => stats.push(s))
      await sleep(2500)
      check('webrtc stats', stats.length > 0, stats.at(-1))
      check('webrtc stayed connected', states.at(-1) === 'connected', states)
      handle.stop()
      await inTarget('tone(false)')
    },

    async idle() {
      await inTarget('setMoving(false); setColor("#285")')
      await sleep(300)
      const handle = await start(win, { kind: 'webrtc' })
      const { states } = await view(handle)
      await until(() => states.includes('connected'), 8000)
      await sleep(1500)
      const a = await inViewer('rtcStats()')
      await sleep(3000)
      const b = await inViewer('rtcStats()')
      check('webrtc, static window: frames keep coming', b.video.frames - a.video.frames >= 15, { in3s: b.video.frames - a.video.frames, total: b.video.frames })
      // A change after a quiet spell must arrive at once, not with the next repeat.
      const delays: number[] = []
      for (let i = 0; i < 8; i++) {
        const red = i % 2 === 0
        await sleep(700 + i * 37)
        const t = Date.now()
        await inTarget(`setColor("${red ? '#c00' : '#00c'}")`)
        let px = [0, 0, 0]
        while (Date.now() - t < 2000 && px[red ? 0 : 2]! < 150) px = await inViewer('pixel(0.5, 0.8)')
        delays.push(Date.now() - t)
      }
      check('webrtc: changes after idling arrive quickly', Math.max(...delays) < 400, { ms: delays })
      handle.stop()
      await inTarget('setMoving(true); setColor("#285")')
    },

    async load() {
      const measure = async (name: string, input: EngineInput, output: EngineOutput, video: VideoParams): Promise<void> => {
        const handle = await start(input, output, video)
        if (output.kind === 'webrtc') await view(handle)
        else record(handle)
        let stats: unknown
        handle.on('stats', s => (stats = s))
        await sleep(2500)
        app.getAppMetrics()
        const pid = BrowserWindow.getAllWindows().find(w => w.webContents.getURL().endsWith('capture.html'))!.webContents.getOSProcessId()
        await sleep(3000)
        const metrics = app.getAppMetrics()
        const cpu = (m: Electron.ProcessMetric | undefined): number => Math.round((m?.cpu.percentCPUUsage ?? 0) * 10) / 10
        check(`load: ${name}`, true, { engine: cpu(metrics.find(m => m.pid === pid)), gpu: cpu(metrics.find(m => m.type === 'GPU')), browser: cpu(metrics.find(m => m.type === 'Browser')), stats })
        handle.stop()
        await sleep(300)
      }
      await measure('webrtc display 1080p30', display, { kind: 'webrtc' }, VIDEO)
      await measure('webrtc display 1080p60', display, { kind: 'webrtc' }, { ...VIDEO, maxFps: 60, hint: 'motion' })
      await measure('mp4 display 1080p30', display, MP4, VIDEO)
      await measure('mp4 display 1080p60', display, MP4, { ...VIDEO, maxFps: 60 })
      const other = await start(display, MP4, { ...VIDEO, maxFps: 60 })
      record(other)
      let otherFps = 0
      other.on('stats', s => (otherFps = s.fps ?? 0))
      await measure('two mp4 displays 60', display, MP4, { ...VIDEO, maxHeight: 720, maxFps: 60 })
      check('load: other of the two', otherFps > 45, { fps: otherFps })
      other.stop()
      await measure('mp4 display native 30', display, MP4, { ...VIDEO, maxWidth: 3840, maxHeight: 2160, bitrateKbps: 20000 })
    },

    async renegotiate() {
      const handle = await start({ kind: 'audio' }, { kind: 'webrtc' }, null)
      const { states } = await view(handle)
      await until(() => states.includes('connected'), 8000)
      handle.update({ input: win, video: VIDEO })
      await sleep(3500)
      const stats = await inViewer('rtcStats()')
      check('webrtc: video added later', (stats.video?.frames ?? 0) > 30, stats)
      handle.stop()
    },

    async pcm() {
      await inTarget('tone(true)')
      const handle = await start({ kind: 'audio' }, PCM, null)
      const got: Array<{ meta: PcmBlockMeta; data: Buffer; at: number }> = []
      handle.on('pcm', (meta, data) => got.push({ meta, data, at: performance.now() }))
      await sleep(5000)
      const n = got.length
      const frames = got.reduce((s, g) => s + g.meta.frames, 0)
      const seconds = (got.at(-1)!.at - got[0]!.at) / 1000
      const gaps = got.slice(1).map((g, i) => g.at - got[i]!.at)
      let expected = got[0]!.meta.frameIndex
      const gapless = got.every(g => {
        const ok = g.meta.frameIndex === expected && g.meta.frames % 352 === 0 && g.data.length === g.meta.frames * 4
        expected += g.meta.frames
        return ok
      })
      check('pcm: gapless 352-frame blocks', gapless && got[0]!.meta.frameIndex === 0, { messages: n, framesPerMessage: got[0]!.meta.frames })
      check('pcm: real-time rate', Math.abs(frames / seconds / 44100 - 1) < 0.02, { rate: Math.round(frames / seconds), maxGapMs: Math.round(Math.max(...gaps)) })
      const all = Buffer.concat(got.slice(50).map(g => g.data))
      const level = (channel: number, frequency: number): number => {
        let s = 0
        let c = 0
        const count = 44100
        for (let i = 0; i < count; i++) {
          const v = all.readInt16LE((i * 2 + channel) * 2)
          s += v * Math.sin((2 * Math.PI * frequency * i) / 44100)
          c += v * Math.cos((2 * Math.PI * frequency * i) / 44100)
        }
        return Math.round((2 * Math.hypot(s, c)) / count)
      }
      const levels = { l1k: level(0, 1000), l3k: level(0, 3000), r1k: level(1, 1000), r3k: level(1, 3000) }
      check('pcm: channels intact', levels.l1k > 10 * levels.l3k && levels.r3k > 10 * levels.r1k, levels)
      handle.setPaused(true)
      await sleep(400)
      const from = got.length
      await sleep(1000)
      const paused = got.slice(from)
      check('pcm pause: silent blocks keep coming', paused.length > 30 && paused.every(g => g.meta.silent), { messages: paused.length })
      handle.setPaused(false)
      await sleep(300)
      check('pcm resume', got.at(-1)!.meta.silent === false)
      handle.stop()
      await inTarget('tone(false)')
    },

    async parallel() {
      await inTarget('tone(true)')
      const t = Date.now()
      const handles = await Promise.all([
        start(display, MP4), start(win, WEBM), start({ kind: 'audio' }, PCM, null), start(win, { kind: 'webrtc' }),
        start(display, MP4, { ...VIDEO, maxHeight: 720, maxWidth: 1280, maxFps: 60 }),
      ])
      const ms = Date.now() - t
      const recs = [handles[0]!, handles[1]!, handles[4]!].map(record)
      let blocks = 0
      handles[2]!.on('pcm', () => blocks++)
      const { states } = await view(handles[3]!)
      const fps: number[] = []
      handles[4]!.on('stats', s => fps.push(s.fps ?? 0))
      await sleep(2000)
      for (let i = 0; i < 4; i++) {
        await sources.refresh() // listing sources must not disturb captures
        await sleep(300)
      }
      await sleep(1500)
      const rtc = await inViewer('rtcStats()')
      check('five pipelines started together', true, { ms, sizes: handles.map(h => [h.width, h.height]) })
      check('sources not mixed up', handles[0]!.width! > 1000 && handles[1]!.width! < 1000 && handles[3]!.width! < 1000 && handles[4]!.height! === 720)
      check('all deliver', recs.every(r => wellFormed(r.of(0)) && r.chunks.length > 3) && blocks > 200 && states.includes('connected') && rtc.video.frames > 60, {
        chunks: recs.map(r => r.chunks.length), blocks, rtcFrames: rtc.video?.frames, fps60: fps,
      })
      const infos = await Promise.all([inspect(recs[0]!.bytes(0), handles[0]!.mimeType!)])
      check('parallel recording plays', infos[0].duration > 8, { duration: infos[0].duration })
      handles.forEach(h => h.stop())
      await inTarget('tone(false)')
    },

    /** Only on request (run.mjs mute): silences this computer's speakers for three seconds. */
    async mute() {
      if (!only.split(',').includes('mute')) return
      await inTarget('tone(true)')
      const handle = await start({ kind: 'audio' }, PCM, null, { ...AUDIO, muteLocal: true })
      let loud = 0
      handle.on('pcm', meta => meta.silent || loud++)
      console.log('speakers muted')
      await sleep(3000)
      check('muted locally, still captured', loud > 100, { loud })
      handle.stop()
      await inTarget('tone(false)')
      await sleep(1500)
      console.log('speakers restored')
    },

    async formats() {
      const caps = await engine.whenReady()
      const results: Record<string, string> = {}
      let ok = true
      for (const f of caps.recorderFormats) {
        const output: EngineOutput = { ...MP4, container: f.container, videoCodec: f.videoCodec, audioCodec: f.audioCodec } as EngineOutput
        const key = `${f.container}/${f.videoCodec ?? '-'}/${f.audioCodec ?? '-'}`
        const t = Date.now()
        try {
          const handle = await start(f.videoCodec ? win : { kind: 'audio' }, output, f.videoCodec ? VIDEO : null)
          const rec = record(handle)
          await until(() => rec.chunks.length > 2, 4000)
          const good = wellFormed(rec.chunks) && (f.container === 'mp4' ? isMp4Init(rec.chunks[0]!.data) : isWebmInit(rec.chunks[0]!.data))
          ok &&= good
          results[key] = `${good ? '' : 'BAD '}${Date.now() - t} ms ${handle.mimeType}`
          handle.stop()
        } catch (err) {
          ok = false
          results[key] = String(err)
        }
      }
      check('every advertised format records', ok, results)
    },

    async player() {
      const source = await start(win, { ...WEBM, videoCodec: 'vp8' } as EngineOutput)
      const clip = record(source)
      await inTarget('tone(true); setColor("#285")')
      await sleep(5000)
      source.stop()
      await inTarget('tone(false)')
      const file = clip.bytes(0)
      const clipInfo = await inspect(file, source.mimeType!)
      const server = createServer((req, res) => {
        const range = /bytes=(\d+)-(\d*)/.exec(req.headers.range ?? '')
        const from = range ? Number(range[1]) : 0
        res.writeHead(range ? 206 : 200, {
          'content-type': 'video/webm', 'accept-ranges': 'bytes', 'content-length': file.length - from,
          ...(range ? { 'content-range': `bytes ${from}-${file.length - 1}/${file.length}` } : {}),
        })
        res.end(file.subarray(from))
      })
      await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve))
      const port = (server.address() as { port: number }).port
      const input: EngineInput = { kind: 'player', url: `http://127.0.0.1:${port}/clip.webm`, hasVideo: true }
      const t = Date.now()
      const [rec, pcm] = await Promise.all([start(input, MP4), start(input, PCM, null)])
      const ms = Date.now() - t
      const states: PlayerState[] = []
      rec.on('player', s => states.push(s))
      const out = record(rec)
      let loud = 0
      pcm.on('pcm', meta => meta.silent || loud++)
      // Like main: the file waits until its consumers are ready.
      await sleep(500)
      check('player: waits for play', loud === 0 && !states.some(s => s.state === 'playing'), states.at(-1))
      rec.player({ action: 'play' })
      await sleep(2000)
      pcm.player({ action: 'pause' })
      await until(() => states.at(-1)?.state === 'paused', 1000)
      const at = states.at(-1)
      await sleep(700)
      check('player: plays, reports, pauses', states.some(s => s.state === 'playing') && at?.state === 'paused' && at.positionSec > 1, { ms, at })
      rec.player({ action: 'seek', positionSec: 0.5 })
      rec.player({ action: 'play' })
      const ended = await until(() => states.at(-1)?.state === 'ended', 9000)
      check('player: seek and end', ended && states.some((s, i) => i > 0 && s.positionSec < states[i - 1]!.positionSec), states.at(-1))
      rec.player({ action: 'seek', positionSec: 0 })
      check('player: replay after the end', await until(() => states.at(-1)?.state === 'playing', 3000))
      const info = await inspect(out.bytes(0), rec.mimeType!)
      check('player: sound and picture recaptured', loud > 50 && info.early.centre[1] > info.early.centre[0] && (info.audio.duration ?? 0) > 3, { loud, early: info.early, size: [info.width, info.height], clip: [clipInfo.width, clipInfo.height, source.width, source.height], audio: info.audio })
      rec.stop()
      pcm.stop()
      await start({ kind: 'player', url: `http://127.0.0.1:${port + 1}/none`, hasVideo: true }, MP4).then(
        h => { h.stop(); check('player: bad URL rejected', false) },
        err => check('player: bad URL rejected', true, String(err)),
      )
      server.close()
      server.closeAllConnections()
    },

    async sync() {
      const handle = await start(win, MP4, { ...VIDEO, maxFps: 60 })
      const rec = record(handle)
      await inTarget('setColor("#000"); setMoving(false)')
      await sleep(500)
      const ownLatencyMs = await inTarget('flashes(6)')
      await sleep(1200)
      handle.stop()
      ;(globalThis as any).__data = rec.bytes(0)
      const result = await inViewer(`require('electron').ipcRenderer.invoke('data').then(d => syncOffset(d, ${JSON.stringify(handle.mimeType)}))`)
      const offsets: number[] = result.offsetsMs.sort((a: number, b: number) => a - b)
      const median = offsets[offsets.length >> 1]
      // Late sound goes unnoticed up to about 120 ms, early sound only up to about 45 ms.
      check('audio/video sync', median !== undefined && median > -45 && median < 120, { offsets, median, ownLatencyMs })
      await inTarget('setColor("#285"); setMoving(true)')
    },

    async previews() {
      engine.setPreviewSources([windowId], 300, 320)
      const handle = await start(win, { kind: 'webrtc' })
      let size: number[] = []
      engine.on('preview', (_id, _jpeg, w, h) => (size = [w, h]))
      await sleep(1500)
      const preview = engine.getPreview(windowId)
      check('previews', preview !== null && preview.jpeg.readUInt16BE(0) === 0xffd8 && preview.version > 1, { bytes: preview?.jpeg.length, version: preview?.version, size })
      engine.setPreviewSources([], 300, 320)
      handle.stop()
    },

    async races() {
      const t = Date.now()
      for (let i = 0; i < 8; i++) {
        const handles = await Promise.all([start(win, { kind: 'webrtc' }), start(display, PCM, null), start(display, { kind: 'webrtc' })])
        handles[0]!.update({ input: display })
        handles[2]!.update({ input: win })
        handles[0]!.setPaused(true)
        handles.forEach(h => h.stop())
      }
      await sleep(500)
      const handle = await start(win, MP4)
      const rec = record(handle)
      check('usable after rapid start/stop', await until(() => rec.chunks.length > 2, 5000), { ms: Date.now() - t })
      handle.stop()
      const t2 = Date.now()
      await start({ kind: 'desktop', sourceId: 'window:99999999:0', audio: false }, MP4).then(
        () => check('missing window rejected', false),
        err => check('missing window rejected', true, { ms: Date.now() - t2, message: String(err) }),
      )
    },

    async crash() {
      const handle = await start(win, MP4)
      const states: unknown[] = []
      handle.on('state', (...a) => states.push(a))
      let lost = 0
      engine.on('lost', () => lost++)
      const engineWindow = BrowserWindow.getAllWindows().find(w => w.webContents.getURL().endsWith('capture.html'))!
      engineWindow.webContents.forcefullyCrashRenderer()
      await until(() => lost > 0, 5000)
      check('crash: reported once', lost === 1 && states.length === 1, states)
      const t = Date.now()
      const again = await start(win, MP4)
      check('crash: next start works', again.state === 'running', { ms: Date.now() - t })
      const second = BrowserWindow.getAllWindows().find(w => w.webContents.getURL().endsWith('capture.html'))!
      second.webContents.reload()
      await until(() => lost > 1, 5000)
      check('reload: treated as lost', lost === 2)
    },

    /** Last: destroys the test window. */
    async closed() {
      const handles = await Promise.all([start(win, MP4), start(win, { kind: 'webrtc' })])
      const states: unknown[] = []
      handles.forEach(h => h.on('state', (...a) => states.push(a)))
      const t = Date.now()
      target.destroy()
      await until(() => states.length >= 2, 5000)
      check('window closed: ended', states.length === 2 && states.every(s => (s as string[])[0] === 'ended'), { ms: Date.now() - t, states })
    },
  }

  for (const [name, run] of Object.entries(tests)) {
    if (only && !only.split(',').includes(name) && name !== 'sources') continue
    try {
      await run()
    } catch (err) {
      check(`${name} threw`, false, err instanceof Error ? err.stack : String(err))
    }
  }
  engine.dispose()
  await sleep(300)
}

setTimeout(() => {
  console.log('FAIL harness timed out')
  app.exit(2)
}, 260_000)
app.on('window-all-closed', () => undefined)
void app.whenReady().then(main).then(
  () => {
    console.log(failures === 0 ? 'all checks passed' : `${failures} check(s) failed`)
    app.exit(failures === 0 ? 0 : 1)
  },
  err => {
    console.log('FAIL', err)
    app.exit(1)
  },
)
