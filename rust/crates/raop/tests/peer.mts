import { once } from 'node:events'
import { startMockReceiver } from '../../../../test/raop/mock-receiver.ts'

const peer = await startMockReceiver({ password: 'loopback-test', dropEvery: 50, autoResend: true })
console.log(JSON.stringify({ port: peer.port }))
process.stdin.resume()
await once(process.stdin, 'end')
await peer.close()

const { st } = peer
console.log(JSON.stringify({
  errors: st.errors,
  audio: st.audio.length,
  nonSilent: st.audio.filter(packet => packet.pcm.some(byte => byte !== 0)).length,
  timing: st.timing.length,
  timingValid: st.timing.every(t => t.originEcho && t.rttMs < 500),
  dropped: st.dropped.length,
  resent: st.resent.length,
  resendValid: st.resent.every(packet => packet.pcm.equals(st.droppedPcm.get(packet.seq)!)),
  keepAlives: st.requests.filter(request => request.method === 'OPTIONS').length - 1,
  volumes: st.volumes,
  flushes: st.flushes.length,
  flushPositionValid: st.flushes.every(({ seq, rtptime }) =>
    st.audio.some(packet => packet.marker && packet.seq === seq && packet.ts === rtptime)
    && st.syncs.some(sync => sync.first && sync.headTs === rtptime)),
  lastRequest: st.requests.at(-1)?.method,
}))
