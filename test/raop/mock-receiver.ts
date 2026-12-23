/**
 * Mock RAOP receiver (shairport-sync behaviour): RTSP over TCP, audio/control/timing over UDP,
 * all on 127.0.0.1. Decrypts and decodes ALAC verbatim / L16 back to s16le PCM and checks
 * the stream invariants as packets arrive; violations go to `errors`.
 */
import { createHash, constants, createDecipheriv, privateDecrypt, randomBytes } from 'node:crypto'
import type { KeyObject } from 'node:crypto'
import { createSocket } from 'node:dgram'
import { createServer } from 'node:net'
import type { AddressInfo, Socket } from 'node:net'

export function alacVerbatimDecode(buf: Uint8Array): { frames: number; pcm: Buffer } {
  let pos = 0
  const get = (n: number): number => {
    let v = 0
    for (let i = 0; i < n; i++, pos++) {
      if (pos >> 3 >= buf.length) throw new Error('ALAC frame truncated')
      v = (v << 1) | ((buf[pos >> 3]! >> (7 - (pos & 7))) & 1)
    }
    return v >>> 0
  }
  if (get(3) !== 1) throw new Error('not a stereo element')
  get(4)
  if (get(12) !== 0) throw new Error('unused header bits set')
  const hasSize = get(1)
  const shift = get(2)
  const escape = get(1)
  if (!escape || shift) throw new Error('compressed ALAC frame')
  const frames = hasSize ? ((get(16) << 16) | get(16)) >>> 0 : 352
  const pcm = Buffer.alloc(frames * 4)
  for (let i = 0; i < frames * 2; i++) pcm.writeUInt16LE(get(16), i * 2)
  if (get(3) !== 7) throw new Error('missing end tag')
  if (Math.ceil(pos / 8) !== buf.length) throw new Error(`frame length ${buf.length}, expected ${Math.ceil(pos / 8)}`)
  return { frames, pcm }
}

export interface AudioPacket {
  seq: number
  ts: number
  ssrc: number
  marker: boolean
  pcm: Buffer
  at: number
}

export interface SyncRecord {
  first: boolean
  headTs: number
  latency: number
  ntpMs: number
  at: number
}

export interface MockOptions {
  password?: string
  rsaPrivateKey?: KeyObject
  /** Answer ANNOUNCE with 453. */
  busy?: boolean
  /** Answer ANNOUNCE with 403 unless POST /auth-setup came first on this connection. */
  needAuthSetup?: boolean
  /** Drop every Nth audio datagram (loss simulation). */
  dropEvery?: number
  /** Request retransmission of dropped packets automatically. */
  autoResend?: boolean
}

const NTP_OFFSET = 2208988800
const ntpToMs = (sec: number, frac: number): number => (sec - NTP_OFFSET) * 1000 + (frac / 4294967296) * 1000

export async function startMockReceiver(opts: MockOptions = {}) {
  const st = {
    requests: [] as Array<{ method: string; uri: string; headers: Record<string, string>; body: Buffer }>,
    audio: [] as AudioPacket[],
    resent: [] as AudioPacket[],
    dropped: [] as number[],
    droppedPcm: new Map<number, Buffer>(),
    /** Packets or syncs sent before a FLUSH that arrived after it (dropped, as receivers do). */
    late: 0,
    syncs: [] as SyncRecord[],
    timing: [] as Array<{ originEcho: boolean; rttMs: number; recvMs: number }>,
    volumes: [] as number[],
    record: null as null | { seq: number; rtptime: number },
    flushes: [] as Array<{ seq: number; rtptime: number }>,
    errors: [] as string[],
    codec: 'alac' as 'alac' | 'l16',
    encrypted: false,
    connections: 0,
  }
  let aes: { key: Buffer; iv: Buffer } | null = null
  let client: { control: number; timing: number } | null = null
  let expectMarker = false
  let expectFirstSync = false
  let last: AudioPacket | null = null
  let audioCount = 0
  const timingSent = new Map<string, number>()
  const nonce = randomBytes(16).toString('hex')
  const sockets = new Set<Socket>()

  const audioSock = createSocket('udp4')
  const ctrlSock = createSocket('udp4')
  const timeSock = createSocket('udp4')

  const decode = (pkt: Buffer): AudioPacket => {
    let payload = pkt.subarray(12)
    if (aes) {
      const n16 = payload.length & ~15
      const d = createDecipheriv('aes-128-cbc', aes.key, aes.iv)
      d.setAutoPadding(false)
      payload = Buffer.concat([d.update(payload.subarray(0, n16)), d.final(), payload.subarray(n16)])
    }
    const pcm = st.codec === 'l16' ? Buffer.from(payload).swap16() : alacVerbatimDecode(payload).pcm
    return { seq: pkt.readUInt16BE(2), ts: pkt.readUInt32BE(4), ssrc: pkt.readUInt32BE(8), marker: (pkt[1]! & 0x80) !== 0, pcm, at: performance.now() }
  }

  audioSock.on('message', pkt => {
    try {
      if (pkt.length < 12 + 16 || pkt[0] !== 0x80 || (pkt[1]! & 0x7f) !== 0x60) throw new Error('bad audio header')
      audioCount++
      if (opts.dropEvery && audioCount % opts.dropEvery === 0) {
        const seq = pkt.readUInt16BE(2)
        st.dropped.push(seq)
        if (opts.autoResend && client) setTimeout(() => requestResend(seq, 1), 5)
        // still validate continuity against the dropped one
        const d = decode(pkt)
        st.droppedPcm.set(seq, d.pcm)
        last = d
        expectMarker = false
        return
      }
      const p = decode(pkt)
      const ref0 = st.flushes.at(-1) ?? st.record
      if (expectMarker && !p.marker && ref0 && ((ref0.seq - p.seq) & 0xffff) > 0 && ((ref0.seq - p.seq) & 0xffff) < 0x8000) {
        st.late++
        return
      }
      if (expectMarker !== p.marker) st.errors.push(`marker ${p.marker} at seq ${p.seq}, expected ${expectMarker}`)
      if (expectMarker) {
        const ref = st.flushes.at(-1) ?? st.record
        if (ref && (ref.seq !== p.seq || ref.rtptime !== p.ts)) st.errors.push(`first packet ${p.seq}/${p.ts} != RTP-Info ${ref.seq}/${ref.rtptime}`)
      } else if (last) {
        if (p.seq !== ((last.seq + 1) & 0xffff)) st.errors.push(`seq jump ${last.seq} -> ${p.seq}`)
        if (p.ts !== ((last.ts + 352) >>> 0)) st.errors.push(`ts step ${(p.ts - last.ts) >>> 0} at seq ${p.seq}`)
        if (p.ssrc !== last.ssrc) st.errors.push('ssrc changed')
      }
      expectMarker = false
      last = p
      st.audio.push(p)
    } catch (err) {
      st.errors.push(`audio: ${(err as Error).message}`)
    }
  })

  ctrlSock.on('message', m => {
    if (m.length >= 2 && m[1] === 0xd4) {
      if (m.length !== 20) return void st.errors.push('sync length')
      const first = m[0] === 0x90
      const ref = st.flushes.at(-1)
      if (expectFirstSync && !first && ref && ((ref.rtptime - m.readUInt32BE(16)) >>> 0) > 0 && ((ref.rtptime - m.readUInt32BE(16)) >>> 0) < 0x80000000) {
        st.late++
        return
      }
      if (first !== expectFirstSync) st.errors.push(`sync first=${first}, expected ${expectFirstSync}`)
      if (m.readUInt16BE(2) !== 7) st.errors.push('sync bytes 2..3 != 7')
      expectFirstSync = false
      st.syncs.push({
        first, headTs: m.readUInt32BE(16), latency: (m.readUInt32BE(16) - m.readUInt32BE(4)) >>> 0,
        ntpMs: ntpToMs(m.readUInt32BE(8), m.readUInt32BE(12)), at: performance.now(),
      })
    } else if (m.length >= 4 && m[1] === 0xd6) {
      try {
        st.resent.push(decode(m.subarray(4)))
      } catch (err) {
        st.errors.push(`resend: ${(err as Error).message}`)
      }
    } else st.errors.push(`unexpected control packet ${m.subarray(0, 2).toString('hex')}`)
  })

  timeSock.on('message', m => {
    if (m.length !== 32 || m[1] !== 0xd3) return void st.errors.push('bad timing reply')
    const origin = m.subarray(8, 16).toString('hex')
    const sentAt = timingSent.get(origin)
    st.timing.push({
      originEcho: sentAt !== undefined, rttMs: sentAt === undefined ? Infinity : performance.now() - sentAt,
      recvMs: ntpToMs(m.readUInt32BE(16), m.readUInt32BE(20)),
    })
  })

  let closed = false
  const sendTimingRequest = (): void => {
    if (!client || closed) return
    const b = Buffer.alloc(32)
    b[0] = 0x80
    b[1] = 0xd2
    b.writeUInt16BE(7, 2)
    randomBytes(8).copy(b, 24)
    timingSent.set(b.subarray(24, 32).toString('hex'), performance.now())
    timeSock.send(b, client.timing, '127.0.0.1')
  }

  const requestResend = (seq: number, count: number): void => {
    if (!client || closed) return
    const b = Buffer.alloc(8)
    b[0] = 0x80
    b[1] = 0xd5
    b.writeUInt16BE(1, 2)
    b.writeUInt16BE(seq, 4)
    b.writeUInt16BE(count, 6)
    ctrlSock.send(b, client.control, '127.0.0.1')
  }

  const md5 = (s: string): string => createHash('md5').update(s).digest('hex')

  const server = createServer(sock => {
    st.connections++
    sockets.add(sock)
    sock.on('close', () => sockets.delete(sock))
    sock.on('error', () => undefined)
    let buf = Buffer.alloc(0)
    let announced = false
    let authSetup = false
    sock.on('data', (d: Buffer | string) => {
      buf = Buffer.concat([buf, typeof d === 'string' ? Buffer.from(d) : d])
      for (;;) {
        const he = buf.indexOf('\r\n\r\n')
        if (he < 0) return
        const lines = buf.subarray(0, he).toString('utf8').split('\r\n')
        const [method = '', uri = ''] = lines[0]!.split(' ')
        const h: Record<string, string> = {}
        for (const l of lines.slice(1)) {
          const i = l.indexOf(':')
          if (i > 0) h[l.slice(0, i).trim().toLowerCase()] = l.slice(i + 1).trim()
        }
        const len = Number(h['content-length'] ?? 0)
        if (buf.length < he + 4 + len) return
        const body = Buffer.from(buf.subarray(he + 4, he + 4 + len))
        buf = buf.subarray(he + 4 + len)
        st.requests.push({ method, uri, headers: h, body })
        const out: Record<string, string> = { CSeq: h.cseq ?? '', Server: 'AirTunes/105.1' }
        let code = 200
        let text = 'OK'
        let resBody = ''
        const fail = (c: number, t: string): void => {
          code = c
          text = t
        }
        if (opts.password && method !== 'OPTIONS') {
          const a = h.authorization ?? ''
          const g = (k: string): string => new RegExp(`${k}="([^"]*)"`).exec(a)?.[1] ?? ''
          const ok = a !== '' && g('response') === md5(`${md5(`${g('username')}:raop:${opts.password}`)}:${nonce}:${md5(`${method}:${g('uri')}`)}`)
          if (!ok) {
            fail(401, 'Unauthorized')
            out['WWW-Authenticate'] = `Digest realm="raop", nonce="${nonce}"`
          }
        }
        if (code === 200) {
          switch (method) {
            case 'OPTIONS':
              out.Public = 'ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER'
              break
            case 'POST':
              if (uri === '/auth-setup') authSetup = true
              break
            case 'ANNOUNCE': {
              if (opts.busy || announced) {
                fail(453, 'Not Enough Bandwidth')
                break
              }
              if (opts.needAuthSetup && !authSetup) {
                fail(403, 'Forbidden')
                break
              }
              const sdp = body.toString('utf8').split('\r\n')
              st.codec = sdp.includes('a=rtpmap:96 L16/44100/2') ? 'l16' : 'alac'
              if (st.codec === 'alac' && !sdp.includes('a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100')) st.errors.push('fmtp line')
              const k = sdp.find(l => l.startsWith('a=rsaaeskey:'))
              const iv = sdp.find(l => l.startsWith('a=aesiv:'))
              if (!!k !== !!iv) {
                fail(456, 'Invalid')
                break
              }
              if (k && iv) {
                if (!opts.rsaPrivateKey) throw new Error('mock has no RSA key')
                aes = {
                  key: privateDecrypt({ key: opts.rsaPrivateKey, padding: constants.RSA_PKCS1_OAEP_PADDING, oaepHash: 'sha1' }, Buffer.from(k.slice(12), 'base64')),
                  iv: Buffer.from(iv.slice(8), 'base64'),
                }
                st.encrypted = true
              }
              announced = true
              break
            }
            case 'SETUP': {
              const t = h.transport ?? ''
              const c = /control_port=(\d+)/.exec(t)
              const tp = /timing_port=(\d+)/.exec(t)
              if (!announced || !c || !tp) {
                fail(451, 'Invalid')
                break
              }
              client = { control: Number(c[1]), timing: Number(tp[1]) }
              out.Transport = `RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port=${ctrlSock.address().port};timing_port=${timeSock.address().port};server_port=${audioSock.address().port}`
              out.Session = '1'
              out['Audio-Jack-Status'] = 'connected; type=analog'
              // shairport-sync asks for the time right after SETUP.
              setTimeout(sendTimingRequest, 0)
              break
            }
            case 'RECORD': {
              if (h.session !== '1') st.errors.push('RECORD without session')
              const m = /seq=(\d+);rtptime=(\d+)/.exec(h['rtp-info'] ?? '')
              if (!m) st.errors.push('RECORD without RTP-Info')
              else st.record = { seq: Number(m[1]), rtptime: Number(m[2]) }
              expectMarker = true
              expectFirstSync = true
              last = null
              out['Audio-Latency'] = '11025'
              break
            }
            case 'SET_PARAMETER': {
              const m = /^volume: (-?\d+\.\d{6})\r\n$/.exec(body.toString('utf8'))
              if (m) st.volumes.push(Number(m[1]))
              else st.errors.push(`SET_PARAMETER body ${JSON.stringify(body.toString('utf8'))}`)
              break
            }
            case 'FLUSH': {
              const m = /seq=(\d+);rtptime=(\d+)/.exec(h['rtp-info'] ?? '')
              if (!m) st.errors.push('FLUSH without RTP-Info')
              else st.flushes.push({ seq: Number(m[1]), rtptime: Number(m[2]) })
              expectMarker = true
              expectFirstSync = true
              last = null
              break
            }
            case 'GET_PARAMETER':
              resBody = 'volume: -20.000000\r\n'
              break
            case 'TEARDOWN':
              out.Connection = 'close'
              break
            default:
              fail(501, 'Not Implemented')
          }
        }
        if (resBody) {
          out['Content-Type'] = 'text/parameters'
          out['Content-Length'] = String(Buffer.byteLength(resBody))
        }
        sock.write(`RTSP/1.0 ${code} ${text}\r\n${Object.entries(out).map(([k, v]) => `${k}: ${v}\r\n`).join('')}\r\n${resBody}`)
        if (method === 'TEARDOWN' && code === 200) sock.end()
      }
    })
  })

  const bindUdp = (s: ReturnType<typeof createSocket>): Promise<void> => new Promise(r => s.bind(0, '127.0.0.1', () => r()))
  await Promise.all([bindUdp(audioSock), bindUdp(ctrlSock), bindUdp(timeSock), new Promise<void>(r => server.listen(0, '127.0.0.1', r))])

  return {
    st,
    port: (server.address() as AddressInfo).port,
    sendTimingRequest,
    requestResend,
    /** Simulates another sender taking over: the receiver drops our control connection. */
    dropConnections(): void {
      for (const s of sockets) s.destroy()
    },
    async close(): Promise<void> {
      if (closed) return
      closed = true
      for (const s of sockets) s.destroy()
      await new Promise(r => server.close(r))
      for (const s of [audioSock, ctrlSock, timeSock]) s.close()
    },
  }
}

export type MockReceiver = Awaited<ReturnType<typeof startMockReceiver>>
