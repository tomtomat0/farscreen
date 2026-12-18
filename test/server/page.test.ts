import { test } from 'node:test'
import assert from 'node:assert/strict'
import { guessName } from '../../src/web/receiver/device.ts'
import { stereoAnswer } from '../../src/web/receiver/sdp.ts'

test('the answer asks for stereo Opus exactly once', () => {
  const sdp = ['v=0', 'm=audio 9 UDP/TLS/RTP/SAVPF 111 0', 'a=rtpmap:111 opus/48000/2', 'a=fmtp:111 minptime=10;useinbandfec=1', 'a=rtpmap:0 PCMU/8000', ''].join('\r\n')
  const once = stereoAnswer(sdp)
  assert.match(once, /a=fmtp:111 minptime=10;useinbandfec=1;stereo=1\r\n/)
  assert.equal(stereoAnswer(once), once)
  assert.match(stereoAnswer('a=rtpmap:96 opus/48000/2\r\n'), /^a=rtpmap:96 opus\/48000\/2\r\na=fmtp:96 stereo=1\r\n$/)
  assert.equal(stereoAnswer('v=0\r\n'), 'v=0\r\n')
  assert.match(stereoAnswer('a=rtpmap:96 opus/48000/2\r\na=fmtp:96 sprop-stereo=1\r\n'), /sprop-stereo=1;stereo=1/)
})

test('name suggestions for common devices', () => {
  const names: Array<[string, string]> = [
    ['Mozilla/5.0 (Linux; Android 9; AFTMM) AppleWebKit/537.36 Silk/108.4 like Chrome/108 Safari/537.36', 'Fire TV'],
    ['Mozilla/5.0 (Web0S; Linux/SmartTV) AppleWebKit/537.36 Chrome/94 Safari/537.36 WebAppManager', 'LG TV'],
    ['Mozilla/5.0 (SMART-TV; LINUX; Tizen 6.0) AppleWebKit/537.36 TV Safari/537.36', 'Samsung TV'],
    ['Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) Safari/604.1', 'iPhone'],
    ['Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/140 Safari/537.36 Edg/140.0', 'Edge on Windows'],
    ['', 'Web browser'],
  ]
  for (const [ua, name] of names) assert.equal(guessName(ua), name, ua)
})
