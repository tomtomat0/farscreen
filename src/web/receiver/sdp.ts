/** Browsers decode Opus as mono unless the receiving side asks for stereo in its answer. */
export function stereoAnswer(sdp: string): string {
  const lines = sdp.split('\r\n')
  const payloads = lines.map(l => /^a=rtpmap:(\d+) opus\/48000/i.exec(l)).filter(m => m !== null).map(m => m[1]!)
  for (const pt of payloads) {
    const i = lines.findIndex(l => l.startsWith(`a=fmtp:${pt} `))
    if (i < 0) {
      lines.splice(lines.findIndex(l => l.startsWith(`a=rtpmap:${pt} `)) + 1, 0, `a=fmtp:${pt} stereo=1`)
    } else if (!/[ ;]stereo=/.test(lines[i]!)) {
      lines[i] += ';stereo=1'
    }
  }
  return lines.join('\r\n')
}
