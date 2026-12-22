/**
 * An AirPlay speaker (RAOP): the receiver of `test/raop/mock-receiver.ts`, which checks every
 * packet, sync and timing answer as it arrives.
 *
 * `node raop.ts --out <folder> [--password <text>]`
 */
import { startMockReceiver } from '../../test/raop/mock-receiver.ts'
import { finish, option, outFolder, pinned, say, stdinEnds } from './common.ts'
import { inspectSound } from './inspect.ts'

outFolder()
const password = option('password')
const peer = await startMockReceiver({ password })
const { st } = peer
const txt = { et: '0', ek: '0', cn: '0,1', ch: '2', sr: '44100', ss: '16', tp: 'UDP', am: 'Peer1,1', pw: password ? 'true' : 'false' }
say('listening', {
  port: peer.port,
  receiver: pinned({
    id: 'airplay:AABBCC001144', family: 'airplay', name: 'Peer Speaker', kind: 'speaker', port: peer.port, auth: password ? 'password' : 'none',
    capabilities: { liveVideo: false, liveAudio: true, mediaVideo: false, mediaAudio: true, images: false, volume: true, liveLatency: 'realtime', subtitles: false },
    meta: { deviceId: 'AABBCC001144', raopPort: String(peer.port), raopTxt: JSON.stringify(txt) },
  }),
})
/** `{"mark": name}` on stdin divides the sound into parts that are judged on their own. */
const marks: Array<{ name: string; from: number }> = [{ name: 'start', from: 0 }]
let pending = ''
process.stdin.on('data', d => {
  const lines = (pending + String(d)).split('\n')
  pending = lines.pop() ?? ''
  for (const line of lines.filter(Boolean)) marks.push({ name: JSON.parse(line).mark, from: st.audio.length })
})
let started = false
setInterval(() => {
  if (!started && st.audio.length) {
    started = true
    say('playing', { how: 'pcm' })
  }
}, 50).unref()

await stdinEnds()
await peer.close()
const parts = await Promise.all(marks.map(async ({ name, from }, i) => {
  const packets = st.audio.slice(from, marks[i + 1]?.from)
  const left = Buffer.alloc(packets.length * 352 * 2)
  packets.forEach((p, n) => {
    for (let f = 0; f < 352; f++) left.writeInt16LE(p.pcm.readInt16LE(f * 4), (n * 352 + f) * 2)
  })
  return { name, packets: packets.length, ...await inspectSound(name, left, 44100) }
}))
finish({
  errors: st.errors, packets: st.audio.length, syncs: st.syncs.length, late: st.late, flushes: st.flushes.length, volumes: st.volumes,
  timing: st.timing.length, timingValid: st.timing.every(t => t.originEcho && t.rttMs < 500), parts,
  requests: [...new Set(st.requests.map(r => r.method))], lastRequest: st.requests.at(-1)?.method,
})
