/** SDP and codec preference helpers. Pure. */

export interface CodecLike {
  mimeType: string
  sdpFmtpLine?: string
}

/**
 * H.264 first because TV browsers decode it in hardware, Constrained Baseline / packetization
 * mode 1 ahead of the other profiles; every other codec stays available as a fallback.
 */
export function orderVideoCodecs<T extends CodecLike>(codecs: T[]): T[] {
  const rank = (c: T): number => {
    const type = c.mimeType.toLowerCase()
    const fmtp = (c.sdpFmtpLine ?? '').toLowerCase()
    if (type === 'video/h264') {
      const mode1 = fmtp.includes('packetization-mode=1')
      const baseline = fmtp.includes('profile-level-id=42e0')
      return (mode1 ? 0 : 3) + (baseline ? 0 : 1)
    }
    if (type === 'video/vp8') return 10
    if (type === 'video/vp9') return 11
    if (type === 'video/av1') return 12
    if (type === 'video/h265') return 13
    return 20 // rtx, red, ulpfec, flexfec
  }
  return codecs
    .map((codec, index) => ({ codec, index }))
    .sort((a, b) => rank(a.codec) - rank(b.codec) || a.index - b.index)
    .map(entry => entry.codec)
}

/** Distinct primary codecs by short name, e.g. ['H264', 'VP8', 'VP9', 'AV1']. */
export function codecNames(codecs: CodecLike[]): string[] {
  const names = orderVideoCodecs(codecs)
    .map(c => c.mimeType.split('/')[1] ?? '')
    .filter(n => n && !/^(rtx|red|ulpfec|flexfec-?\d*)$/i.test(n))
  return [...new Set(names)]
}

/**
 * The sender takes its Opus channel count and its first bandwidth guess from the remote answer.
 * Browsers answer with mono speech defaults, so ask for stereo music and a quick start.
 */
export function tuneAnswer(sdp: string, options: { startVideoKbps: number }): string {
  const lines = sdp.split(/\r\n|\n/)
  const out: string[] = []
  const opus = new Set<string>()
  const video = new Set<string>()
  let section = ''
  for (const line of lines) {
    if (line.startsWith('m=')) section = line.slice(2, 7)
    const map = /^a=rtpmap:(\d+) ([^/]+)\//.exec(line)
    if (!map) continue
    if (section === 'audio' && map[2]!.toLowerCase() === 'opus') opus.add(map[1]!)
    if (section === 'video' && /^(h264|vp8|vp9|av1|h265)$/i.test(map[2]!)) video.add(map[1]!)
  }
  const extra = (pt: string): string[] =>
    opus.has(pt)
      ? ['stereo=1', 'sprop-stereo=1', 'maxaveragebitrate=256000', 'useinbandfec=1', 'usedtx=0']
      : video.has(pt)
        ? [`x-google-start-bitrate=${Math.round(options.startVideoKbps)}`]
        : []
  const withFmtp = new Set(lines.map(l => /^a=fmtp:(\d+) /.exec(l)?.[1]).filter(pt => pt !== undefined))
  for (const line of lines) {
    const fmtp = /^a=fmtp:(\d+) (.*)$/.exec(line)
    if (fmtp && extra(fmtp[1]!).length > 0) {
      const add = extra(fmtp[1]!)
      const keys = new Set(add.map(p => p.split('=')[0]))
      const kept = fmtp[2]!.split(';').map(p => p.trim()).filter(p => p && !keys.has(p.split('=')[0]))
      out.push(`a=fmtp:${fmtp[1]} ${[...kept, ...add].join(';')}`)
      continue
    }
    out.push(line)
    const map = /^a=rtpmap:(\d+) /.exec(line)
    if (map && !withFmtp.has(map[1]!) && extra(map[1]!).length > 0) out.push(`a=fmtp:${map[1]} ${extra(map[1]!).join(';')}`)
  }
  return out.join('\r\n')
}
