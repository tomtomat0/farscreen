/**
 * A DLNA renderer (SOAP control of AVTransport, RenderingControl and ConnectionManager) whose
 * player really fetches the URL. Strict where TVs are: SOAPACTION, the service in the body and
 * metadata that names the same URL.
 *
 * `node dlna.ts --out <folder> [--port <n>]`
 * SSDP is left out: Windows' own service holds port 1900, so the receiver is a pinned one.
 */
import { createServer } from 'node:http'
import type { AddressInfo } from 'node:net'
import { HOST, finish, outFolder, pinned, port, say, stdinEnds } from './common.ts'
import { Player } from './player.ts'

const player = new Player(outFolder(), { 'User-Agent': 'DLNADOC/1.50 Peer/1.0', 'transferMode.dlna.org': 'Streaming', 'getcontentFeatures.dlna.org': '1' })
const errors: string[] = []
const actions: string[] = []
let state = 'NO_MEDIA_PRESENT'
let uri = ''
let volume = 20

const plain = (text: string): string =>
  text.replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&quot;/g, '"').replace(/&apos;/g, "'").replace(/&amp;/g, '&')
const clock = (sec: number): string => {
  const s = Math.floor(sec)
  return [s / 3600, (s / 60) % 60, s % 60].map(n => String(Math.floor(n)).padStart(2, '0')).join(':')
}

const server = createServer((req, res) => {
  let body = ''
  req.on('data', d => (body += d))
  req.on('end', () => {
    if (req.url === '/rc.xml') {
      return res.end('<scpd><serviceStateTable><stateVariable><name>Volume</name><allowedValueRange><minimum>0</minimum><maximum>40</maximum></allowedValueRange></stateVariable></serviceStateTable></scpd>')
    }
    const called = /^"(urn:schemas-upnp-org:service:\w+:1)#(\w+)"$/.exec(String(req.headers.soapaction))
    if (req.method !== 'POST' || !called || !body.includes(`xmlns:u="${called[1]}"`)) {
      errors.push(`bad call: ${req.method} ${req.url} ${req.headers.soapaction}`)
      res.statusCode = 400
      return res.end()
    }
    const [, service, action] = called as unknown as [string, string, string]
    const arg = (name: string): string => plain(new RegExp(`<${name}[^>]*>([^]*?)</${name}>`).exec(body)?.[1] ?? '')
    if (actions.at(-1) !== action) actions.push(action)
    const play = player.current
    let out = ''
    switch (action) {
      case 'SetAVTransportURI': {
        uri = arg('CurrentURI')
        const meta = arg('CurrentURIMetaData')
        const named = plain(/<res[^>]*>([^<]*)<\/res>/.exec(meta)?.[1] ?? '')
        if (named !== uri) errors.push(`the metadata names ${named || 'no URL'}, not ${uri}`)
        const protocol = /protocolInfo="([^"]*)"/.exec(meta)?.[1]
        say('load', { url: uri, protocol })
        play?.stop()
        state = 'STOPPED'
        break
      }
      case 'Play':
        if (state === 'PAUSED_PLAYBACK') play?.pause(false)
        else player.load(uri)
        state = 'PLAYING'
        break
      case 'Pause':
        play?.pause(true)
        state = 'PAUSED_PLAYBACK'
        break
      case 'Stop':
        play?.stop()
        state = 'STOPPED'
        break
      case 'Seek': {
        const [h = 0, m = 0, s = 0] = arg('Target').split(':').map(Number)
        play?.seek(h * 3600 + m * 60 + s)
        break
      }
      case 'GetTransportInfo': {
        const loading = state === 'PLAYING' && play?.state === 'loading'
        out = `<CurrentTransportState>${loading ? 'TRANSITIONING' : state}</CurrentTransportState><CurrentTransportStatus>OK</CurrentTransportStatus><CurrentSpeed>1</CurrentSpeed>`
        break
      }
      case 'GetPositionInfo':
        out = `<Track>1</Track><TrackDuration>${clock(play?.durationSec ?? 0)}</TrackDuration><RelTime>${clock(play?.positionSec ?? 0)}</RelTime>`
        break
      case 'GetVolume':
        out = `<CurrentVolume>${volume}</CurrentVolume>`
        break
      case 'SetVolume':
        volume = Number(arg('DesiredVolume'))
        break
      case 'GetMute':
        out = '<CurrentMute>0</CurrentMute>'
        break
      case 'SetMute':
        break
      default:
        errors.push(`unknown action ${action}`)
        res.statusCode = 500
        return res.end()
    }
    res.setHeader('Content-Type', 'text/xml; charset="utf-8"')
    res.end(`<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:${action}Response xmlns:u="${service}">${out}</u:${action}Response></s:Body></s:Envelope>`)
  })
})
setInterval(() => {
  if (state === 'PLAYING' && player.current?.ended) {
    state = 'STOPPED'
    say('finished')
  }
}, 100).unref()

await new Promise<void>(r => server.listen(port, HOST, r))
const at = (server.address() as AddressInfo).port
const base = `http://${HOST}:${at}`
const service = (name: string): string => `urn:schemas-upnp-org:service:${name}:1`
say('listening', {
  port: at,
  receiver: pinned({
    id: 'dlna:peer-tv', family: 'dlna', name: 'Peer TV', kind: 'tv', port: at,
    capabilities: { liveVideo: true, liveAudio: true, mediaVideo: true, mediaAudio: true, images: true, volume: true, liveLatency: 'seconds', subtitles: true },
    meta: {
      location: `${base}/desc.xml`, sink: 'video/mp4,video/mpeg,video/mp2t,audio/mpeg,image/jpeg',
      avUrl: `${base}/av`, avType: service('AVTransport'), rcUrl: `${base}/rc`, rcType: service('RenderingControl'), rcScpd: `${base}/rc.xml`,
    },
  }),
})

await stdinEnds()
finish({ errors, actions, plays: await player.report() })
