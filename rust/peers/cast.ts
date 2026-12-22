/**
 * A Chromecast: the device of `test/cast/mock-device.ts`, whose player keeps fetching what it was
 * told to load and reports where it is.
 *
 * `node cast.ts --out <folder> [--port 8009]`
 */
import { MockCastDevice } from '../../test/cast/mock-device.ts'
import { HOST, finish, outFolder, pinned, port, say, stdinEnds } from './common.ts'
import { Player } from './player.ts'

const player = new Player(outFolder(), { 'User-Agent': 'Mozilla/5.0 CrKey/1.56.500000' })
const device: any = new MockCastDevice()

/** LOAD is answered as soon as the first bytes are there, as the real player does. */
device.fetch = async (url: string): Promise<boolean> => {
  say('load', { url })
  const play = player.load(url)
  while (play.state === 'loading') await new Promise(r => setTimeout(r, 20))
  return play.state === 'playing'
}
const onMedia = device.onMedia.bind(device)
device.onMedia = (peer: unknown, m: unknown, p: any, answer: unknown): void => {
  const play = player.current
  if (p.type === 'PLAY') play?.pause(false)
  if (p.type === 'PAUSE') play?.pause(true)
  if (p.type === 'SEEK') play?.seek(p.currentTime)
  if (p.type === 'STOP') play?.stop()
  onMedia(peer, m, p, answer)
}
setInterval(() => {
  const play = player.current
  const media = device.media
  if (!play || !media || media.playerState === 'IDLE') return
  media.currentTime = play.positionSec
  if (play.durationSec !== null) media.media = { ...media.media, duration: play.durationSec }
  if (play.ended) {
    device.media = { ...media, playerState: 'IDLE', idleReason: 'FINISHED' }
    device.broadcastMedia()
    device.media = null
    say('finished')
  }
}, 100).unref()

await new Promise<void>(r => device.server.listen(port, HOST, r))
device.port = device.server.address().port
const video = { liveVideo: true, liveAudio: true, mediaVideo: true, mediaAudio: true, images: true, volume: true, liveLatency: 'seconds', subtitles: true }
say('listening', {
  port: device.port,
  receiver: pinned({ id: 'cast:00112233445566778899aabbccddeeff', family: 'cast', name: 'Peer Chromecast', kind: 'tv', port: device.port, capabilities: video, meta: {} }),
})

await stdinEnds()
finish({ errors: device.protocolErrors, requests: device.received.map((r: any) => r.payload.type), plays: await player.report() })
